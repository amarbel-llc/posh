//! RFC 0001 §3: the TLV capability table that rides behind the EXTENSION
//! bit (0x02) of both datagram directions. Unknown ids are preserved on
//! decode and ignored by consumers; malformed tables reject the message.

use crate::error::{Error, Result};

/// Reserved flags bit (both directions): a capability table follows the
/// flags byte. Permanent; never reuse for anything else.
pub const FLAG_EXTENSION: u8 = 0x02;

/// Capability ids (RFC 0001 registry). 224..=255 are experimental-only.
pub const CAP_PROTOCOL_VERSION: u8 = 0;
pub const CAP_EXIT_STATUS: u8 = 1;
/// Scrollback sync (RFC 0002 §1). Client entry: 1-byte payload requesting a
/// ring depth in units of 256 rows (`0` = server default), advertising that
/// the client understands the `BODY_SCROLLBACK` frame body. Server entry:
/// empty payload, acknowledging it will emit scrollback bodies.
pub const CAP_SCROLLBACK: u8 = 3;
/// Incremental frame sync (#15, prototype). Client entry (empty payload):
/// "I understand the `BODY_MORPH` frame body and will apply its forward
/// escape-delta to my existing terminal model instead of reparsing a full
/// dump". The client advertises this only behind the `POSH_FRAMESYNC=morph`
/// opt-in, so a default session never negotiates it and the byte stream is
/// unchanged. The server emits Morph bodies only when the peer advertised
/// this; a `Full` keyframe is always the fallback (first frame, base
/// mismatch, alt-screen/resize transitions).
pub const CAP_MORPH: u8 = 4;
/// Base-integrity checksums (RFC 0006). Client entry (empty payload): "I verify
/// the diff base of a `BODY_DIFF_SUM`/`BODY_MORPH_SUM` body against my own held
/// dump before applying, and re-ack + request a resync on a mismatch instead of
/// reconstructing against a divergent base". The server emits the checksummed
/// body variants only when the peer advertised this; a baseline peer keeps
/// receiving plain `BODY_DIFF`/`BODY_MORPH`. Catches a base divergence that the
/// content-blind prefix/suffix diff would otherwise mis-apply (#94) or wedge on.
pub const CAP_BASE_SUM: u8 = 5;
/// SSH agent forwarding (FDR 0004). Both directions, empty payload: "I
/// participate in agent forwarding on this connection." Per RFC 0001's rules a
/// side MUST NOT send [`CAP_AGENT_DATA`]/[`CAP_AGENT_ACK`] until it has seen
/// this from the peer; baseline peers skip the unknown id untouched. Ids
/// 6/7/8, not the 2/3/4 the original design proposed — 3/4/5 were taken by
/// SCROLLBACK/MORPH/BASE_SUM, and 2 is held for the anticipated TERM_FEATURES.
///
/// The three agent ids and the chunk helpers below carry `#[allow(dead_code)]`
/// until their callers land: the remote endpoint negotiates and serves them
/// (FDR 0004 work item 3), the client proxy drives them (item 4).
#[allow(dead_code)]
pub const CAP_AGENT_FORWARD: u8 = 6;
/// One contiguous chunk of the sender's agent byte stream (FDR 0004). Payload
/// is a `u64` big-endian stream offset followed by up to [`AGENT_DATA_MAX`]
/// bytes. Multiple entries may appear in one message; their offsets MUST be
/// contiguous within the message. The agent stream itself is the reliable
/// cumulative byte stream (`sync::AgentStream`); these entries are just how it
/// rides inside `ClientMessage`/`ServerFrame` without a body-format change.
#[allow(dead_code)]
pub const CAP_AGENT_DATA: u8 = 7;
/// Cumulative ack of the peer's agent stream (FDR 0004): payload is a single
/// `u64` big-endian offset, one past the last contiguous byte received.
#[allow(dead_code)]
pub const CAP_AGENT_ACK: u8 = 8;
/// Lossy-relay marker (RFC 0008 §3, the Phase 3 frame relay). Client entry
/// (empty payload): "I relay your frames onto a LOSSY link (encrypted UDP to a
/// remote posh client), so do NOT self-ack me — advance my diff base only on a
/// forwarded `Tag::FrameAck`." The session daemon's per-client `FrameProducer`
/// then runs in the same ack-gated, base-anchored mode it uses for a real UDP
/// peer (each new frame supersedes the last unacked one, so the relay keeps only
/// O(1) retransmit state). A reliable local client never sends this, so its
/// stream stays byte-identical to today (self-acked, always-diff, DumpDiff). Id 9
/// — the next free low id after the agent trio (6/7/8); id 2 stays reserved for
/// the anticipated TERM_FEATURES.
pub const CAP_LOSSY: u8 = 9;

/// Scrollback stream v2 (RFC 0009 §1): scrollback leaves the visible frame
/// sequence and gains its own cumulative acknowledgement. Client entry: 10-byte
/// payload — ring depth u8 (256-row units, `0` = server default, as RFC 0002),
/// epoch u8 (the epoch the client is accumulating in), acked_sb_rows u64 LE
/// (cumulative rows accepted this epoch) — the per-message scrollback ack.
/// Server entry: 2-byte payload {0x02, epoch u8} acknowledging v2 and naming
/// the current epoch (bumped on a reflow-invalidating reset, e.g. a width
/// change; the client clears its ring and zeroes its count on a bump).
pub const CAP_SCROLLBACK2: u8 = 10;

/// Kitty keyboard capability of the client's REAL terminal (RFC 0010). Client
/// entry: 1-byte payload carrying the kitty keyboard progressive-enhancement
/// flag set the client's outer terminal supports, as the low 5 bits
/// (disambiguate=1, report-events=2, report-alternate=4, report-all=8,
/// report-text=16). A `0` payload means "the terminal implements the kitty
/// keyboard protocol but reports no enhancement flags"; the cap's ABSENCE means
/// "unknown / not advertised" (a terminal without the protocol MUST NOT
/// advertise it). The daemon answers the in-session app's `CSI ? u` query from
/// the effective (conservative-intersection across attached frame clients)
/// value, since under frame transport the raw query never reaches the real
/// terminal. Complements FDR 0013 (the outbound flag mirror).
pub const CAP_KITTY_KEYBOARD: u8 = 11;

/// Local write-buffer coalescing (posh#137). Client entry (empty payload): "I am
/// a local stream-socket client — do NOT self-ack me; advance my diff base only
/// on my `Tag::FrameAck`, and coalesce my queued visible frames so a burst
/// cannot grow `write_buf` past `MAX_CLIENT_BACKLOG` and get me dropped." Unlike
/// [`CAP_LOSSY`] (the UDP relay, which also selects MorphDelta, stamps
/// `base_sum`, and runs lossy scrollback), a coalescing client keeps the plain
/// local semantics: DumpDiff, no `base_sum`, reliable in-order scrollback. It
/// exists so the local client gets the mosh-style latest-state-only bound
/// WITHOUT inheriting the relay's wire-negotiated behaviors. The daemon
/// truncates a still-un-sent trailing visible frame and re-encodes the latest
/// against the acked base rather than appending a second (never touching a
/// partially-sent frame). Runtime-toggleable via [`FRAME_ACK_COALESCE_OFF`], so
/// a wedged coalescing path can fall back to today's self-ack+append behavior
/// without dropping the session. Id 12 — next free after
/// [`CAP_KITTY_KEYBOARD`]. See auto-memory posh-client-backlog-disconnect.
pub const CAP_COALESCE: u8 = 12;

/// Server identity (RFC 0013). Client entry (empty payload): "send me your
/// identity" — advertised on every message while the client holds no ident
/// (and again after a RESYNC), so delivery is reliable with zero steady-state
/// cost once held. Server entry: an encoded [`ServerIdent`] (version, git
/// sha, pid, start time), attached to frames while the request is advertised.
/// The always-available half of server introspection: the About palette view
/// answers "what build is the far end" from it.
pub const CAP_SERVER_IDENT: u8 = 13;
/// On-demand server state (RFC 0013): the RELEASED request id for the
/// [`ServerDiag`] payload that experimental [`CAP_DIAG`] carries in a debug
/// posture (posh#150 — shipping consumers must not ride the 224..=255 band).
/// Client entry (empty payload): "attach your live state to frames" —
/// advertised for a bounded window after the palette About command. Server
/// entry: the [`ServerDiag`] payload, byte-identical to CAP_DIAG's, attached
/// under whichever id the client requested with.
pub const CAP_SERVER_STATE: u8 = 14;
/// Session activity label (RFC 0013 §5). Client entry (empty payload): "tell
/// me what this session is running" — rides every message (two bytes), so
/// a relay/bridge forwards it to the daemon like the RFC 0014 entries.
/// Server entry: an encoded [`SessionActivity`] — the PTY's foreground
/// process and the terminal title — attached to the first frame after the
/// request and again whenever either changes (never every frame). Display
/// data only: the viewport's fallback title when the session sets none, the
/// palette's About view.
pub const CAP_SESSION_ACTIVITY: u8 = 15;
/// Client identity (RFC 0014 §1): the `SERVER_IDENT` layout under the client
/// id. UNSOLICITED (RFC 0001 amendment): sent on the first message, after any
/// resync, and at a slow cadence; a relay forwards it unchanged so the daemon
/// holds the ORIGINATING client's identity. A server never sends it.
pub const CAP_CLIENT_IDENT: u8 = 16;
/// Client echo/transport state (RFC 0014 §2): the model in effect, the
/// escalation-control and gate bit sets, codec, SRTT/RTO, thresholds, and
/// outcome counters. UNSOLICITED: on connect, on any non-counter change, and
/// at a 5 s heartbeat (≤ 1/s). Grows by appending — a reader keeps the known
/// prefix. Display/diagnostic only; never gates behavior. Codec:
/// [`crate::introspect`].
pub const CAP_CLIENT_STATE: u8 = 17;
/// Enclosing-session client lines (RFC 0014 §5): a local attach made inside a
/// session forwards the outer session's status-socket client lines as opaque
/// text, once on `Tag::Init`, so the inner daemon can show what the outer
/// session is viewed through. Expected to be subsumed by FDR 0012.
pub const CAP_CLIENT_UPSTREAM: u8 = 18;
/// Why the session ended (posh#194): server entry on shutdown-flagged
/// frames, next to `EXIT_STATUS` — an encoded [`SessionEnd`], so a viewport
/// can tell a shell `exit` from a `posh kill` or a signaled daemon. Sent
/// only when the origin knew (a daemon end reaches the roaming client
/// through the relay / bridge unchanged). Display only.
pub const CAP_EXIT_CAUSE: u8 = 19;
/// The session's kind (design 2026-09-21 §1): server entry, one byte
/// (`SessionKind::to_byte`), attached to the same visible frame as the
/// client's FIRST `SESSION_ACTIVITY` entry and never again — a session's
/// kind is fixed at create time. A relay / M2 bridge forwards it unchanged;
/// a standalone Arch-A server (an ephemeral shell, no daemon) never sends
/// it. Display / policy on the viewport side only (the FDR 0016 stack and
/// the leave prompt); an old client ignores the id.
pub const CAP_SESSION_KIND: u8 = 20;
/// RFC 0016 §2: the push-cmd offer, a request/answer pair like
/// `SESSION_ACTIVITY`'s. Client → server (empty): "I can push". Server →
/// client (empty), once, beside the first activity answer: "offered". Only a
/// local attach and the M2 bridge carry the client half — never the relay,
/// which cannot report a re-home back to its viewport (ADR 0007).
pub const CAP_PUSH_CMD: u8 = 21;
/// RFC 0016 §3: client → server, a push-cmd request: a nonzero big-endian
/// u64 token, then a reserved command field no sender uses yet. Served once
/// per token; the token is seeded into the created session so a repeat that
/// lands there after the re-home is ignored too.
pub const CAP_PUSH_CMD_REQUEST: u8 = 22;
/// Paced delivery (posh#225; RFC 0008 §3.2, FDR 0021). Client entry: "decide
/// what to send me at send time". A session daemon then builds at most one
/// fresh visible frame for this client per send opportunity — its outgoing
/// buffer empty and its last fresh frame acked or a wait elapsed — from the
/// terminal as it is then, instead of one per PTY read. Payload: a version
/// byte ([`PACED_VERSION`]); later versions append fields a v1 reader
/// ignores. Init-only on the session socket; an M2 bridge carries the
/// viewport's entry into the daemon Init, a relay does not (ADR 0007), so a
/// relayed viewport is unpaced. A server never sends it.
pub const CAP_PACED: u8 = 23;
/// The [`CAP_PACED`] payload version this build writes.
pub const PACED_VERSION: u8 = 1;
/// Scrollback v2 extent (RFC 0009 §3.1; posh#225 Stage 4, posh#243). Client
/// entry: a version byte ([`SCROLLBACK2_EXTENT_VERSION`]) asking the server
/// to report its extent; Init-persistent on the session socket (an M2
/// bridge carries it, a relay does not — ADR 0007). Server entry: version,
/// epoch, the rows available in the epoch, and the row below which nothing
/// in the epoch will be sent again — so a client can tell rows the server
/// evicted (not received) from a body lost on the wire (held for the
/// resend). Later versions append; readers ignore trailing bytes. Its own
/// id because the id-10 server entry's decoder is exact-length: an old
/// viewport would stop adopting epochs if that entry grew.
pub const CAP_SCROLLBACK2_EXTENT: u8 = 24;
/// The [`CAP_SCROLLBACK2_EXTENT`] payload version this build writes.
pub const SCROLLBACK2_EXTENT_VERSION: u8 = 1;
/// TCP forwarding (RFC 0017 §7). Client entry (empty payload): "do you serve
/// `forward` channels?", sent by a mux daemon wherever it sends the
/// [`CAP_SERVER_IDENT`] request. Server entry: one byte, the version of the
/// RFC 0017 payload it speaks ([`TCP_FORWARD_VERSION`]), on the frame that
/// carries its identity. A server that predates RFC 0017, or whose host
/// refuses the kind, sends its identity alone — which is how a client tells
/// "unsupported" from "not heard yet".
pub const CAP_TCP_FORWARD: u8 = 25;
/// The [`CAP_TCP_FORWARD`] payload version this build writes and accepts.
pub const TCP_FORWARD_VERSION: u8 = 1;
/// Agent service state (RFC 0011 §5.1, posh#273). Client entry only: one
/// byte, an [`AgentService`], on every mux-daemon heartbeat — whether the
/// client is serving `agent` channels right now, and if not, why. The
/// remote endpoint reports it on its status socket and logs its changes, so
/// a failure on the host names its cause. Display/diagnostic only: the
/// client still answers every refused OPEN with FAIL. A server never sends
/// it; an older server ignores it. (26 is held by RFC 0018, proposed.)
pub const CAP_AGENT_SERVICE: u8 = 27;

/// The [`CAP_AGENT_SERVICE`] payload: why the client is or is not serving
/// the agent to this host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentService {
    /// A posh session to this host is open on the client, and the client
    /// forwards an agent: requests are served.
    Serving,
    /// No posh session to this host is open on the client (FDR 0014: the
    /// agent is served only while one is), so every request is refused.
    NoSession,
    /// The client's endpoint forwards no agent at all (forwarding off, or no
    /// agent socket on the client).
    NoAgent,
}

impl AgentService {
    pub fn to_byte(self) -> u8 {
        match self {
            AgentService::Serving => 1,
            AgentService::NoSession => 2,
            AgentService::NoAgent => 3,
        }
    }

    /// `None` for an unknown byte (a newer client): the reader says only
    /// what it knows.
    pub fn from_byte(b: u8) -> Option<AgentService> {
        match b {
            1 => Some(AgentService::Serving),
            2 => Some(AgentService::NoSession),
            3 => Some(AgentService::NoAgent),
            _ => None,
        }
    }

    /// The token status lines and the state record use.
    pub fn token(self) -> &'static str {
        match self {
            AgentService::Serving => "on",
            AgentService::NoSession => "off-no-session",
            AgentService::NoAgent => "off-no-agent",
        }
    }

    pub fn from_token(s: &str) -> Option<AgentService> {
        [AgentService::Serving, AgentService::NoSession, AgentService::NoAgent]
            .into_iter()
            .find(|a| a.token() == s)
    }

    /// The cap entry a heartbeat carries.
    pub fn cap(self) -> Cap {
        Cap {
            id: CAP_AGENT_SERVICE,
            payload: vec![self.to_byte()],
        }
    }
}
/// PROTOTYPE (opt-in via `POSH_APP_MODAL`, not in the RFC 0001 registry): the
/// viewport can render an app-presented modal (`Tag::Modal`,
/// `session/modal.rs`). Client entry, empty payload, Init-persistent on the
/// session socket; the daemon sends `show` only to a connection that carried
/// it. Rides the EXPERIMENTAL band (224..=255) on purpose, so it holds no
/// registered id: a real allocation (or its removal) frees nothing to collide
/// with. Never relayed.
pub const CAP_APP_MODAL: u8 = 240;

/// Why a session ended, as its daemon (or a standalone server) knew it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEnd {
    /// The shell (the session's command) exited on its own.
    Exited,
    /// `posh kill` (the daemon received a kill request).
    Killed,
    /// The daemon was signaled (SIGTERM / SIGINT / SIGHUP …) and shut down.
    Signaled(u8),
    /// The daemon failed internally (its poll / listening socket broke).
    Failed,
}

impl SessionEnd {
    /// The short human phrase a notice uses — the cause and, always, the
    /// numeric status (FDR 0020): `ended (exit 1)`, `killed (posh kill,
    /// status 129)`, `ended (daemon got SIGTERM, status 143)`.
    pub fn label(self, exit_code: i32) -> String {
        match self {
            SessionEnd::Exited => format!("ended (exit {exit_code})"),
            SessionEnd::Killed => format!("killed (posh kill, status {exit_code})"),
            SessionEnd::Signaled(signo) => {
                format!("ended (daemon got {}, status {exit_code})", signal_name(signo))
            }
            SessionEnd::Failed => format!("ended (daemon failed, status {exit_code})"),
        }
    }
}

fn signal_name(signo: u8) -> String {
    match signo {
        1 => "SIGHUP".to_string(),
        2 => "SIGINT".to_string(),
        9 => "SIGKILL".to_string(),
        15 => "SIGTERM".to_string(),
        n => format!("signal {n}"),
    }
}

/// The `EXIT_CAUSE` payload: a kind byte (1 exited, 2 killed, 3 signaled,
/// 4 failed), then the signal number for kind 3. The same bytes ride the
/// session daemon's IPC `ExitCause` record.
pub fn encode_exit_cause(end: SessionEnd) -> Vec<u8> {
    match end {
        SessionEnd::Exited => vec![1],
        SessionEnd::Killed => vec![2],
        SessionEnd::Signaled(signo) => vec![3, signo],
        SessionEnd::Failed => vec![4],
    }
}

/// `None` for an unknown kind (a newer origin), so the reader keeps saying
/// only what it knows.
pub fn decode_exit_cause(payload: &[u8]) -> Option<SessionEnd> {
    Some(match payload {
        [1, ..] => SessionEnd::Exited,
        [2, ..] => SessionEnd::Killed,
        [3, signo, ..] => SessionEnd::Signaled(*signo),
        [4, ..] => SessionEnd::Failed,
        _ => return None,
    })
}

/// The static identity a server reports under [`CAP_SERVER_IDENT`]: what the
/// operator's `posh version` would print on the far host, plus the process
/// facts that anchor it to a specific run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerIdent {
    pub version: String,
    pub git_sha: String,
    pub pid: u32,
    pub start_unix_ms: u64,
}

impl ServerIdent {
    /// The build IDENTITY: `<version>+<sha>`, the same string the far end's
    /// `posh version` prints. Two peers are running the SAME build iff this
    /// matches — the version alone does not identify a build (one host
    /// routinely runs several daemons reporting one `POSH_VERSION`), which is
    /// why the two fields stay separate on the wire and are joined only here.
    ///
    /// SemVer treats everything after `+` as build metadata, so this string is
    /// comparable for EQUALITY and carries NO ordering: to ask which peer is
    /// newer, compare `version` — never this.
    pub fn build(&self) -> String {
        format!("{}+{}", self.version, self.git_sha)
    }
}

/// Format version of the [`ServerIdent`] payload; bumped on layout change,
/// and an unknown value is REJECTED by [`decode_server_ident`] (the requester
/// keeps its "unknown" display rather than misparsing a future layout).
const SERVER_IDENT_FMT: u8 = 1;

/// Encode a [`ServerIdent`] as its cap entry: fmt version, pid (u32 LE),
/// start time (u64 LE), then the two length-prefixed strings. Strings are
/// truncated to 80 bytes so the entry always fits the table's `len: u8`
/// budget with room to spare.
pub fn encode_server_ident(ident: &ServerIdent) -> Cap {
    let clamp = |s: &str| -> Vec<u8> {
        let mut b = s.as_bytes().to_vec();
        b.truncate(80);
        b
    };
    let (ver, sha) = (clamp(&ident.version), clamp(&ident.git_sha));
    let mut payload = Vec::with_capacity(15 + ver.len() + sha.len());
    payload.push(SERVER_IDENT_FMT);
    payload.extend_from_slice(&ident.pid.to_le_bytes());
    payload.extend_from_slice(&ident.start_unix_ms.to_le_bytes());
    payload.push(ver.len() as u8);
    payload.extend_from_slice(&ver);
    payload.push(sha.len() as u8);
    payload.extend_from_slice(&sha);
    Cap {
        id: CAP_SERVER_IDENT,
        payload,
    }
}

/// Decode a [`CAP_SERVER_IDENT`] payload. Errors on a short payload, a bad
/// string length, or an unknown format version — the peer is authenticated,
/// so a mismatch is corruption or a future layout, and the consumer keeps
/// its previous (or absent) ident rather than trusting a misparse.
pub fn decode_server_ident(payload: &[u8]) -> Result<ServerIdent> {
    let err = || Error::from("malformed SERVER_IDENT payload");
    if payload.len() < 14 || payload[0] != SERVER_IDENT_FMT {
        return Err(err());
    }
    let pid = u32::from_le_bytes(payload[1..5].try_into().unwrap());
    let start_unix_ms = u64::from_le_bytes(payload[5..13].try_into().unwrap());
    let take_str = |off: usize| -> Result<(String, usize)> {
        let len = *payload.get(off).ok_or_else(err)? as usize;
        let end = off + 1 + len;
        let bytes = payload.get(off + 1..end).ok_or_else(err)?;
        Ok((String::from_utf8_lossy(bytes).into_owned(), end))
    };
    let (version, off) = take_str(13)?;
    let (git_sha, end) = take_str(off)?;
    if end != payload.len() {
        return Err(err());
    }
    Ok(ServerIdent {
        version,
        git_sha,
        pid,
        start_unix_ms,
    })
}

/// What a session is running, as the daemon observes it (RFC 0013 §5): the
/// PTY's foreground-process command (empty when unknown) and the terminal
/// title the shell/app last set (empty when none).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SessionActivity {
    pub process: String,
    pub title: String,
}

impl SessionActivity {
    /// The §5 rendered label: `title · process` when a title is set, else
    /// the process alone; empty when both are.
    pub fn label(&self) -> String {
        let (title, process) = (self.title.trim(), self.process.trim());
        match (title.is_empty(), process.is_empty()) {
            (false, false) => format!("{title} \u{b7} {process}"),
            (false, true) => title.to_string(),
            (true, false) => process.to_string(),
            (true, true) => String::new(),
        }
    }
}

/// What a session IS, as its creator stated at create time and the daemon
/// stores for the session's life (design: docs/plans/2026-09-21-session-
/// stack-ux-design.md §1). `Anonymous` is a `:+` / picker create-new
/// auto-id session; `Named` is one the user named (the default for every
/// caller that says nothing); `System` is reserved for a daemon-owned
/// session hosting a tool instead of a shell (nothing creates one yet).
/// `Unknown` is the reading of a daemon that predates the field. A
/// session never changes kind; naming is never consulted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SessionKind {
    #[default]
    Unknown,
    Anonymous,
    Named,
    System,
}

impl SessionKind {
    /// The one-byte wire form (`0` unknown, `1` anonymous, `2` named,
    /// `3` system): the IPC `SessionInfo` tail carries it and so does the
    /// [`CAP_SESSION_KIND`] frame entry.
    pub fn to_byte(self) -> u8 {
        match self {
            SessionKind::Unknown => 0,
            SessionKind::Anonymous => 1,
            SessionKind::Named => 2,
            SessionKind::System => 3,
        }
    }

    /// Any byte outside the known set reads `Unknown` (a newer origin).
    pub fn from_byte(b: u8) -> SessionKind {
        match b {
            1 => SessionKind::Anonymous,
            2 => SessionKind::Named,
            3 => SessionKind::System,
            _ => SessionKind::Unknown,
        }
    }

    /// The spelling the `--kind` flag (added by Task 4 of the 2026-09-21
    /// plan) and the `posh list --json` `kind` field (Task 6) use.
    pub fn as_str(self) -> &'static str {
        match self {
            SessionKind::Unknown => "unknown",
            SessionKind::Anonymous => "anonymous",
            SessionKind::Named => "named",
            SessionKind::System => "system",
        }
    }

    /// Parse a `--kind` value (the flag Task 4 adds). Only the CREATABLE
    /// kinds parse: `system` is reserved and `unknown` is never stated.
    pub fn parse(s: &str) -> Option<SessionKind> {
        match s {
            "anonymous" => Some(SessionKind::Anonymous),
            "named" => Some(SessionKind::Named),
            _ => None,
        }
    }
}

/// Format version of the [`SessionActivity`] payload (§5.1).
const SESSION_ACTIVITY_FMT: u8 = 1;

/// Encode a [`SessionActivity`] as its cap entry (§5.1): fmt byte, then the
/// length-prefixed process command and title, each truncated to 128 bytes
/// on a char boundary.
pub fn encode_session_activity(a: &SessionActivity) -> Cap {
    fn clamp(s: &str) -> &[u8] {
        let mut end = s.len().min(128);
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        &s.as_bytes()[..end]
    }
    let (process, title) = (clamp(&a.process), clamp(&a.title));
    let mut payload = Vec::with_capacity(3 + process.len() + title.len());
    payload.push(SESSION_ACTIVITY_FMT);
    payload.push(process.len() as u8);
    payload.extend_from_slice(process);
    payload.push(title.len() as u8);
    payload.extend_from_slice(title);
    Cap {
        id: CAP_SESSION_ACTIVITY,
        payload,
    }
}

/// Decode a [`CAP_SESSION_ACTIVITY`] payload. Rejects an unknown format
/// version, a truncated field, or trailing bytes (§5.1); the consumer keeps
/// its previously held label on rejection.
pub fn decode_session_activity(payload: &[u8]) -> Result<SessionActivity> {
    let err = || Error::from("malformed SESSION_ACTIVITY payload");
    if payload.first() != Some(&SESSION_ACTIVITY_FMT) {
        return Err(err());
    }
    let take_str = |off: usize| -> Result<(String, usize)> {
        let len = *payload.get(off).ok_or_else(err)? as usize;
        let end = off + 1 + len;
        let bytes = payload.get(off + 1..end).ok_or_else(err)?;
        Ok((String::from_utf8_lossy(bytes).into_owned(), end))
    };
    let (process, off) = take_str(1)?;
    let (title, end) = take_str(off)?;
    if end != payload.len() {
        return Err(err());
    }
    Ok(SessionActivity { process, title })
}

/// Encode a session's kind as its [`CAP_SESSION_KIND`] entry: one byte.
pub fn encode_session_kind(kind: SessionKind) -> Cap {
    Cap {
        id: CAP_SESSION_KIND,
        payload: vec![kind.to_byte()],
    }
}

/// Decode a [`CAP_SESSION_KIND`] payload: `None` for anything but exactly
/// one byte (malformed); an unknown byte value reads `Unknown`, per
/// [`SessionKind::from_byte`].
pub fn decode_session_kind(payload: &[u8]) -> Option<SessionKind> {
    match payload {
        [b] => Some(SessionKind::from_byte(*b)),
        _ => None,
    }
}

/// The [`CAP_PUSH_CMD`] offer: an empty entry.
pub fn encode_push_cmd() -> Cap {
    Cap {
        id: CAP_PUSH_CMD,
        payload: Vec::new(),
    }
}

/// A [`CAP_PUSH_CMD_REQUEST`] carrying `token` and nothing after it.
pub fn encode_push_cmd_request(token: u64) -> Cap {
    Cap {
        id: CAP_PUSH_CMD_REQUEST,
        payload: token.to_be_bytes().to_vec(),
    }
}

/// The token of a [`CAP_PUSH_CMD_REQUEST`]: `None` when the payload is
/// shorter than 8 bytes or the token is 0 (reserved). Bytes after the token
/// are the reserved command field (RFC 0016 §3), ignored here.
pub fn decode_push_cmd_request(payload: &[u8]) -> Option<u64> {
    let token = u64::from_be_bytes(payload.get(..8)?.try_into().ok()?);
    (token != 0).then_some(token)
}

/// This build's [`CAP_PACED`] entry.
pub fn encode_paced() -> Cap {
    Cap {
        id: CAP_PACED,
        payload: vec![PACED_VERSION],
    }
}

/// The version of a [`CAP_PACED`] payload: `None` when it is empty or names
/// version 0 (malformed: the entry is ignored and the client is unpaced).
/// Bytes after the version byte belong to later versions and are ignored.
pub fn decode_paced(payload: &[u8]) -> Option<u8> {
    payload.first().copied().filter(|v| *v != 0)
}

/// Mask a received [`CAP_KITTY_KEYBOARD`] payload to the valid low-5-bit flag
/// range (RFC 0010 Security Considerations): a malformed or oversized payload is
/// treated as "capability absent" (`None`), never trusted out of range.
pub fn decode_kitty_keyboard(payload: &[u8]) -> Option<u8> {
    match payload {
        [flags] => Some(flags & 0x1f),
        _ => None,
    }
}

/// The client's [`CAP_SCROLLBACK2`] entry, decoded (RFC 0009 §1/§3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scrollback2Client {
    pub ring_depth: u8,
    pub epoch: u8,
    pub acked_rows: u64,
}

/// Encode the client's per-message SCROLLBACK2 entry (advertisement + ack).
pub fn encode_scrollback2_client(c: &Scrollback2Client) -> Cap {
    let mut payload = Vec::with_capacity(10);
    payload.push(c.ring_depth);
    payload.push(c.epoch);
    payload.extend_from_slice(&c.acked_rows.to_le_bytes());
    Cap {
        id: CAP_SCROLLBACK2,
        payload,
    }
}

/// Decode a client SCROLLBACK2 payload. Exactly 10 bytes; anything else is
/// malformed (authenticated peer: corruption or an unknown future version) and
/// the entry is ignored by the consumer.
pub fn decode_scrollback2_client(payload: &[u8]) -> Result<Scrollback2Client> {
    if payload.len() != 10 {
        return Err(Error::from("SCROLLBACK2 client payload is not 10 bytes"));
    }
    Ok(Scrollback2Client {
        ring_depth: payload[0],
        epoch: payload[1],
        acked_rows: u64::from_le_bytes(payload[2..10].try_into().unwrap()),
    })
}

/// Encode the server's SCROLLBACK2 acknowledgement: version byte 0x02 + the
/// current epoch.
pub fn encode_scrollback2_ack(epoch: u8) -> Cap {
    Cap {
        id: CAP_SCROLLBACK2,
        payload: vec![0x02, epoch],
    }
}

/// Decode a server SCROLLBACK2 acknowledgement, returning the epoch. The
/// version byte must be 0x02.
pub fn decode_scrollback2_ack(payload: &[u8]) -> Result<u8> {
    if payload.len() != 2 || payload[0] != 0x02 {
        return Err(Error::from("SCROLLBACK2 ack payload is not {0x02, epoch}"));
    }
    Ok(payload[1])
}

/// A server's [`CAP_SCROLLBACK2_EXTENT`] entry, decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scrollback2Extent {
    pub epoch: u8,
    /// Rows the epoch's row space holds (the next row scrolled is this one).
    pub avail_rows: u64,
    /// No body of this epoch will start below this row again; rows below it
    /// that a client lacks are permanently lost to it.
    pub evicted_upto: u64,
}

impl Scrollback2Extent {
    /// Fold in a `newer` extent of the same epoch (the caller's to check):
    /// each field takes the maximum, so a reordered older entry never
    /// lowers what is held (RFC 0009 §3.1: both only grow within an epoch).
    pub fn merge(&mut self, newer: &Self) {
        self.avail_rows = self.avail_rows.max(newer.avail_rows);
        self.evicted_upto = self.evicted_upto.max(newer.evicted_upto);
    }
}

/// The v1 server payload: version, epoch, two u64 LE fields.
const SCROLLBACK2_EXTENT_V1_LEN: usize = 18;

/// A client's [`CAP_SCROLLBACK2_EXTENT`] entry: "report your extent".
pub fn encode_scrollback2_extent_request() -> Cap {
    Cap {
        id: CAP_SCROLLBACK2_EXTENT,
        payload: vec![SCROLLBACK2_EXTENT_VERSION],
    }
}

/// The version of a client [`CAP_SCROLLBACK2_EXTENT`] payload, as
/// [`decode_paced`]: `None` when it is empty or names version 0 (malformed:
/// the client is treated as not asking). Bytes after the version are ignored.
pub fn decode_scrollback2_extent_request(payload: &[u8]) -> Option<u8> {
    payload.first().copied().filter(|v| *v != 0)
}

/// A server's [`CAP_SCROLLBACK2_EXTENT`] entry.
pub fn encode_scrollback2_extent(x: &Scrollback2Extent) -> Cap {
    let mut payload = Vec::with_capacity(SCROLLBACK2_EXTENT_V1_LEN);
    payload.push(SCROLLBACK2_EXTENT_VERSION);
    payload.push(x.epoch);
    payload.extend_from_slice(&x.avail_rows.to_le_bytes());
    payload.extend_from_slice(&x.evicted_upto.to_le_bytes());
    Cap {
        id: CAP_SCROLLBACK2_EXTENT,
        payload,
    }
}

/// Decode a server [`CAP_SCROLLBACK2_EXTENT`] payload: `None` for version 0
/// or fewer than 18 bytes; bytes past the v1 fields belong to later
/// versions and are ignored.
pub fn decode_scrollback2_extent(payload: &[u8]) -> Option<Scrollback2Extent> {
    let p = payload.get(..SCROLLBACK2_EXTENT_V1_LEN)?;
    if p[0] == 0 {
        return None;
    }
    Some(Scrollback2Extent {
        epoch: p[1],
        avail_rows: u64::from_le_bytes(p[2..10].try_into().ok()?),
        evicted_upto: u64::from_le_bytes(p[10..18].try_into().ok()?),
    })
}

/// Max agent-stream bytes carried by one [`CAP_AGENT_DATA`] entry: the table's
/// `len: u8` budget (255) minus the 8-byte `u64` offset prefix. Keeping agent
/// data as length-prefixed entries (rather than a negotiated body-layout
/// change) leaves the message bodies byte-identical in every negotiation
/// state, at ~1.2% framing overhead.
#[allow(dead_code)]
pub const AGENT_DATA_MAX: usize = u8::MAX as usize - AGENT_DATA_OFFSET_LEN; // 247

/// Bytes of `u64` big-endian stream offset prefixing every [`CAP_AGENT_DATA`]
/// payload. Subtract it from an entry's payload length to get the agent bytes
/// it carries — which is how the senders count what they actually emitted for
/// the posh#142 telemetry, since a payload is never shorter than this prefix.
pub const AGENT_DATA_OFFSET_LEN: usize = 8;

/// Max [`CAP_AGENT_DATA`] entries one message carries. The table length is a
/// `count: u8`, so the whole table (agent data + protocol version + scrollback +
/// any other caps) must stay under 256 entries; emitting the entire unacked
/// agent tail unbounded would overflow that count and silently corrupt the
/// frame. We cap agent data well below 255 to leave headroom for the handful
/// of non-agent caps, bounding one message at ~`MAX_AGENT_DATA_CAPS *
/// AGENT_DATA_MAX` ≈ 59 KB of agent bytes; the unsent tail rides the next
/// message (the stream is cumulative, so a prefix is always valid).
#[allow(dead_code)]
pub const MAX_AGENT_DATA_CAPS: usize = 239;

/// Server transport-state piggyback (#6, diagnostic). Experimental id (224, the
/// bottom of RFC 0001's 224..=255 experimental range) rather than a registered
/// low id: this is a debug-only, off-by-default aid whose payload layout may
/// change, so it intentionally avoids the stable registry. Client entry (empty
/// payload): "attach your live transport state to each frame so my SIGUSR2 dump
/// can show both sides of a wedge." A remote `posh-server` has no local socket
/// to `SIGUSR2`, so its `current_num`/`acked_num`/`outstanding`/`term_gen`/
/// `pty_open` are otherwise a blind spot when triaging a stall from the client.
/// The client advertises this in a debug posture (POSH_DEBUG_LOG set, or
/// POSH_WEDGE_WATCHDOG explicitly on — its #117 default-on state does not
/// count) and whenever agent forwarding is active (FDR 0004: to
/// power the agent-forwarding diagnostic with the server endpoint's state), so a
/// default session — no debug, no forwarding — never negotiates it and pays no
/// per-frame overhead. Server entry: a [`ServerDiag`] payload (see
/// [`encode_server_diag`]); its v2 form also carries the [`AgentDiag`] endpoint
/// state.
pub const CAP_DIAG: u8 = 224;

/// Evolved-predictor metric forwarding (RFC 0007 §3). Experimental id (like
/// CAP_DIAG) because the payload tracks the metric-vector schema and may evolve.
/// Client entry (empty payload): "I run an evolved GP predictor; attach the
/// remote-host metric terminals to each frame." Advertised only when a GP
/// species is active, so a default session never negotiates it. Server entry:
/// the [`encode_metrics`] payload (load/mem/frontmost-app/proc-count/fg-proc,
/// plus the v2 server counters retransmit-rate/dump-vt-us).
pub const CAP_METRICS: u8 = 225;

/// The post-table format version we implement (payload of
/// [`CAP_PROTOCOL_VERSION`]).
pub const PROTOCOL_VERSION: u8 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cap {
    pub id: u8,
    pub payload: Vec<u8>,
}

/// count:u8, then count × (id:u8, len:u8, payload).
pub fn encode_table(caps: &[Cap]) -> Vec<u8> {
    debug_assert!(caps.len() <= u8::MAX as usize);
    let mut out = vec![caps.len() as u8];
    for c in caps {
        debug_assert!(c.payload.len() <= u8::MAX as usize);
        out.push(c.id);
        out.push(c.payload.len() as u8);
        out.extend_from_slice(&c.payload);
    }
    out
}

/// Parses a table from the head of `data`; returns the entries and the
/// number of bytes consumed. Bounds-checked: count/len are peer-controlled
/// (RFC 0001 security considerations) — truncation is an error, never an
/// over-read or panic.
pub fn decode_table(data: &[u8]) -> Result<(Vec<Cap>, usize)> {
    let Some(&count) = data.first() else {
        return Err(Error::from("capability table truncated"));
    };
    let mut caps = Vec::with_capacity(count as usize);
    let mut at = 1;
    for _ in 0..count {
        let (Some(&id), Some(&len)) = (data.get(at), data.get(at + 1)) else {
            return Err(Error::from("capability entry truncated"));
        };
        at += 2;
        let end = at + len as usize;
        let Some(payload) = data.get(at..end) else {
            return Err(Error::from("capability payload truncated"));
        };
        caps.push(Cap {
            id,
            payload: payload.to_vec(),
        });
        at = end;
    }
    Ok((caps, at))
}

/// The table this build sends in every message: protocol version plus the
/// given direction-specific capabilities.
pub fn own_table(extra: &[Cap]) -> Vec<Cap> {
    let mut t = vec![Cap {
        id: CAP_PROTOCOL_VERSION,
        payload: vec![PROTOCOL_VERSION],
    }];
    t.extend_from_slice(extra);
    t
}

pub fn find(caps: &[Cap], id: u8) -> Option<&Cap> {
    caps.iter().find(|c| c.id == id)
}

/// Every entry with the given id, in table order. Agent data arrives as
/// multiple [`CAP_AGENT_DATA`] entries per message (unlike the at-most-once
/// caps [`find`] serves), so consumers iterate these in order to rebuild the
/// contiguous chunk run.
#[allow(dead_code)]
pub fn find_all(caps: &[Cap], id: u8) -> impl Iterator<Item = &Cap> {
    caps.iter().filter(move |c| c.id == id)
}

// ---------------------------------------------------------------------------
// Agent-stream chunking (FDR 0004). Agent bytes ride inside the existing
// caps table as length-prefixed entries, so the message bodies never change
// shape. These helpers convert between a `(stream offset, bytes)` view of the
// agent stream and the AGENT_DATA/AGENT_ACK cap payloads — they know nothing
// about `sync::AgentStream`, exactly as the rest of this module knows nothing
// about its consumers.

/// Splits a contiguous agent-stream run starting at `base` into AGENT_DATA
/// caps of at most [`AGENT_DATA_MAX`] bytes each, with contiguous offsets. An
/// empty `data` produces no entries (nothing to (re)transmit). At most
/// [`MAX_AGENT_DATA_CAPS`] entries are emitted: the table count is a `u8`, so a
/// large unacked tail is sent as a prefix here and the rest rides the next
/// message (the stream is cumulative — a prefix is always a valid send, and
/// retransmission carries the remainder). Without this cap a >~59 KB pending
/// buffer would produce >255 entries and overflow the table's count byte.
#[allow(dead_code)]
pub fn encode_agent_data(base: u64, data: &[u8]) -> Vec<Cap> {
    let mut out = Vec::new();
    let mut offset = base;
    for chunk in data.chunks(AGENT_DATA_MAX).take(MAX_AGENT_DATA_CAPS) {
        let mut payload = Vec::with_capacity(8 + chunk.len());
        payload.extend_from_slice(&offset.to_be_bytes());
        payload.extend_from_slice(chunk);
        out.push(Cap {
            id: CAP_AGENT_DATA,
            payload,
        });
        offset += chunk.len() as u64;
    }
    out
}

/// Reads one AGENT_DATA payload into its `(offset, bytes)` view. A payload
/// shorter than the 8-byte offset prefix is malformed (the peer is
/// authenticated, so this is corruption, not an attack to absorb).
#[allow(dead_code)]
pub fn decode_agent_data(payload: &[u8]) -> Result<(u64, &[u8])> {
    let Some(head) = payload.get(..8) else {
        return Err(Error::from("AGENT_DATA payload shorter than offset prefix"));
    };
    let offset = u64::from_be_bytes(head.try_into().unwrap());
    Ok((offset, &payload[8..]))
}

/// The AGENT_ACK cap for a cumulative-ack offset.
#[allow(dead_code)]
pub fn encode_agent_ack(offset: u64) -> Cap {
    Cap {
        id: CAP_AGENT_ACK,
        payload: offset.to_be_bytes().to_vec(),
    }
}

/// Reads an AGENT_ACK payload (a bare `u64`). A wrong-length payload is
/// malformed.
#[allow(dead_code)]
pub fn decode_agent_ack(payload: &[u8]) -> Result<u64> {
    let bytes: [u8; 8] = payload
        .try_into()
        .map_err(|_| Error::from("AGENT_ACK payload is not a u64"))?;
    Ok(u64::from_be_bytes(bytes))
}

// ---------------------------------------------------------------------------
// Server transport-state piggyback (#6). The server's live frame/ack/pty state
// rides one CAP_DIAG entry per frame so the client's SIGUSR2 dump can show the
// far side of a wedge it cannot SIGUSR2 directly. A plain fixed-layout payload
// (no length-prefixed chunking like agent data) — it is always one entry.

/// The server transport state the client mirrors into its dump (#6). These are
/// exactly the fields the server's own SIGUSR2 dump reports that the client
/// cannot otherwise see: is the server still producing frames (`current_num`
/// advancing), what does it think we have acked (`acked_num`), how many frames
/// are in flight / being retransmitted (`outstanding`), is its terminal still
/// changing (`term_gen`), and is the shell still alive (`pty_open`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServerDiag {
    pub current_num: u64,
    pub acked_num: u64,
    pub term_gen: u64,
    pub outstanding: u32,
    pub pty_open: bool,
    /// The server process's pid (#83 debug): lets a client wedge be mapped to
    /// the exact remote `posh-server` log for a session, without a port→pid
    /// lookup on the server host. 0 from a pre-pid (v1/v2) server.
    pub pid: u32,
    /// The server's agent-forwarding endpoint state (FDR 0004), present
    /// when the server is forwarding (it has an `AgentEndpoint`). `None` from a
    /// server with forwarding disabled, or a v1 (transport-only) payload.
    pub agent: Option<AgentDiag>,
}

/// The server `AgentEndpoint` state the client mirrors into its agent-forwarding
/// diagnostic (FDR 0004): how many channels are live, the next channel
/// id it will assign, and whether `agent/sock` still points at the server's own
/// socket (false once a roam/takeover stole it, or if it is missing/dangling).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentDiag {
    pub live_channels: u32,
    /// Also the cumulative count of channels ever opened, plus one (ids start at
    /// 1 and never repeat). On an idle connection this MUST stay put — a steadily
    /// climbing value with no agent use is the shipped signal for a spurious-open
    /// regression like posh#147, which went unnoticed only because nobody read it.
    pub next_channel_id: u32,
    pub symlink_ok: bool,
    /// Cumulative agent-stream bytes handed to the wire, **including re-sends**.
    pub bytes_sent: u64,
    /// Cumulative DISTINCT agent-stream bytes ever queued. `bytes_sent` minus
    /// this is what cumulative-only acknowledgement costs: the unacked tail is
    /// re-encoded onto every message until the peer acks it, so on a lossy path
    /// the difference is the retransmission overhead a selective ack would avoid
    /// (posh#142). Equal values mean nothing was ever re-sent.
    pub bytes_queued: u64,
}

impl AgentDiag {
    /// Agent bytes put on the wire that the peer had already been sent — what
    /// cumulative-only acknowledgement has cost (posh#142).
    ///
    /// The saturation is load-bearing, not defensive dressing: bytes can be
    /// QUEUED and never emitted (a connection that dies before its next
    /// message), which makes `queued` exceed `sent`. Nothing was re-sent in that
    /// case, and zero is the honest answer.
    pub fn resent(&self) -> u64 {
        self.bytes_sent.saturating_sub(self.bytes_queued)
    }
}

/// Versioned by length. The 29-byte transport core is current_num | acked_num |
/// term_gen (u64 BE each) | outstanding (u32 BE) | pty_open (u8). A u32 BE `pid`
/// (#83) appends 4 bytes; the [`AgentDiag`] (FDR 0004, when `d.agent` is `Some`)
/// appends 9, and its stream counters (posh#142) a further 16 (two u64 BE). This
/// encoder always writes the pid and, with an agent, always the counters — so it
/// emits 33 bytes (no agent) or 58 (with agent); the decoder still accepts the
/// older 29/38/42. Well under the 255-byte cap budget.
///
/// A peer too old to know length 58 drops the whole record rather than the two
/// new fields — the same trade the agent block itself made when it introduced
/// 38/42. Acceptable for `CAP_DIAG` specifically: it is an experimental-range id
/// (224) carrying diagnostics, so losing a report on version skew costs
/// visibility, never correctness.
pub fn encode_server_diag(d: &ServerDiag) -> Cap {
    let mut payload = Vec::with_capacity(58);
    payload.extend_from_slice(&d.current_num.to_be_bytes());
    payload.extend_from_slice(&d.acked_num.to_be_bytes());
    payload.extend_from_slice(&d.term_gen.to_be_bytes());
    payload.extend_from_slice(&d.outstanding.to_be_bytes());
    payload.push(d.pty_open as u8);
    payload.extend_from_slice(&d.pid.to_be_bytes());
    if let Some(a) = &d.agent {
        payload.extend_from_slice(&a.live_channels.to_be_bytes());
        payload.extend_from_slice(&a.next_channel_id.to_be_bytes());
        payload.push(a.symlink_ok as u8);
        payload.extend_from_slice(&a.bytes_sent.to_be_bytes());
        payload.extend_from_slice(&a.bytes_queued.to_be_bytes());
    }
    Cap {
        id: CAP_DIAG,
        payload,
    }
}

/// Reads a [`ServerDiag`] payload. Five valid shapes (by length): 29 = core
/// only (pre-pid); 33 = core + pid; 38 = core + agent (pre-pid); 42 = core +
/// pid + agent (pre-counters); 58 = core + pid + agent + stream counters. A
/// pid-less peer decodes with `pid = 0`; a counter-less peer decodes with zeroed
/// byte counters, which read as "nothing sent, nothing re-sent" and so cannot be
/// mistaken for a measurement. Any other length is malformed (the peer is
/// authenticated, so this is corruption or an unknown future version, not an
/// attack to absorb) and is dropped by the consumer.
pub fn decode_server_diag(payload: &[u8]) -> Result<ServerDiag> {
    let u64_at = |o: usize| u64::from_be_bytes(payload[o..o + 8].try_into().unwrap());
    let u32_at = |o: usize| u32::from_be_bytes(payload[o..o + 4].try_into().unwrap());
    // (pid, agent-block offset, counters present) keyed on the payload length.
    let (pid, agent_off, counters) = match payload.len() {
        29 => (0u32, None, false),
        33 => (u32_at(29), None, false),
        38 => (0u32, Some(29usize), false),
        42 => (u32_at(29), Some(33usize), false),
        58 => (u32_at(29), Some(33usize), true),
        _ => return Err(Error::from("CAP_DIAG payload is not 29/33/38/42/58 bytes")),
    };
    let agent = agent_off.map(|o| AgentDiag {
        live_channels: u32_at(o),
        next_channel_id: u32_at(o + 4),
        symlink_ok: payload[o + 8] != 0,
        bytes_sent: if counters { u64_at(o + 9) } else { 0 },
        bytes_queued: if counters { u64_at(o + 17) } else { 0 },
    });
    Ok(ServerDiag {
        current_num: u64_at(0),
        acked_num: u64_at(8),
        term_gen: u64_at(16),
        outstanding: u32_at(24),
        pty_open: payload[28] != 0,
        pid,
        agent,
    })
}

/// Number of `f64` metric fields in a [`CAP_METRICS`] payload (RFC 0007 §3,
/// in order): load1, mem_avail_frac, frontmost_app, proc_count, fg_proc_id,
/// then the v2 server-side counters retransmit_rate (server retransmits/sec
/// over the sample window) and dump_vt_us (the server's most-recent frame-dump
/// cost). Absent terminals are encoded as `NaN`.
pub const METRICS_FIELDS: usize = 7;
/// `CAP_METRICS` payload version. v2 appended the two server-side counters
/// (retransmit_rate, dump_vt_us) after v1's five `remote_*` host terminals.
const METRICS_VERSION: u8 = 2;

/// Encode the remote metric terminals as a [`CAP_METRICS`] payload: a version
/// byte then `METRICS_FIELDS` little-endian `f64`s. Categorical ids are passed
/// as their `f64` value; absent terminals as `NaN`.
pub fn encode_metrics(fields: [f64; METRICS_FIELDS]) -> Cap {
    let mut payload = Vec::with_capacity(1 + 8 * METRICS_FIELDS);
    payload.push(METRICS_VERSION);
    for f in fields {
        payload.extend_from_slice(&f.to_le_bytes());
    }
    Cap {
        id: CAP_METRICS,
        payload,
    }
}

/// Decode a [`CAP_METRICS`] payload. Returns `None` on a version mismatch or a
/// short payload (the client then keeps its previous values), never panicking
/// on peer-controlled bytes.
pub fn decode_metrics(payload: &[u8]) -> Option<[f64; METRICS_FIELDS]> {
    if payload.first().copied()? != METRICS_VERSION {
        return None;
    }
    let body = payload.get(1..1 + 8 * METRICS_FIELDS)?;
    let (fields, []) = body.as_chunks::<8>() else {
        return None;
    };
    let mut out = [f64::NAN; METRICS_FIELDS];
    for (slot, field) in out.iter_mut().zip(fields) {
        *slot = f64::from_le_bytes(*field);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_service_round_trips_byte_and_token_and_rejects_unknown() {
        for s in [AgentService::Serving, AgentService::NoSession, AgentService::NoAgent] {
            assert_eq!(AgentService::from_byte(s.to_byte()), Some(s));
            assert_eq!(AgentService::from_token(s.token()), Some(s));
            assert_eq!(s.cap().id, CAP_AGENT_SERVICE);
        }
        assert_eq!(AgentService::from_byte(0), None);
        assert_eq!(AgentService::from_byte(9), None, "a newer client's byte is unknown, not guessed");
        assert_eq!(AgentService::from_token("maybe"), None);
    }

    #[test]
    fn scrollback2_extent_merge_takes_each_fields_maximum() {
        let x = |avail_rows, evicted_upto| Scrollback2Extent {
            epoch: 3,
            avail_rows,
            evicted_upto,
        };
        let mut held = x(100, 40);
        held.merge(&x(90, 50));
        assert_eq!(held, x(100, 50), "per field, not the newer entry wholesale");
        held.merge(&x(80, 10));
        assert_eq!(held, x(100, 50), "an older entry lowers nothing");
        held.merge(&x(120, 60));
        assert_eq!(held, x(120, 60));
    }

    #[test]
    fn server_ident_roundtrips_and_rejects_truncation() {
        let ident = ServerIdent {
            version: "0.3.2".into(),
            git_sha: "e76fb8f".into(),
            pid: 4242,
            start_unix_ms: 1_755_000_000_000,
        };
        let cap = encode_server_ident(&ident);
        assert_eq!(cap.id, CAP_SERVER_IDENT);
        assert_eq!(decode_server_ident(&cap.payload).unwrap(), ident);
        for cut in 0..cap.payload.len() {
            assert!(
                decode_server_ident(&cap.payload[..cut]).is_err(),
                "cut={cut} decoded"
            );
        }
        // An unknown format version is rejected, not misparsed.
        let mut future = cap.payload.clone();
        future[0] = 2;
        assert!(decode_server_ident(&future).is_err());
    }

    #[test]
    fn introspection_cap_ids_are_released_band() {
        // posh#150: the shipping introspection path must NOT ride the
        // 224..=255 experimental band CAP_DIAG sits in — pinning the exact
        // registry ids (13/14) pins the released-band placement with them.
        assert_eq!(CAP_SERVER_IDENT, 13);
        assert_eq!(CAP_SERVER_STATE, 14);
        assert_eq!(CAP_SESSION_ACTIVITY, 15);
    }

    #[test]
    fn session_activity_roundtrips_labels_and_rejects_malformed() {
        let a = SessionActivity {
            process: "vim".into(),
            title: "~/notes".into(),
        };
        let cap = encode_session_activity(&a);
        assert_eq!(cap.id, CAP_SESSION_ACTIVITY);
        assert_eq!(decode_session_activity(&cap.payload).unwrap(), a);
        assert_eq!(a.label(), "~/notes \u{b7} vim");
        assert_eq!(
            SessionActivity {
                process: "fish".into(),
                title: String::new()
            }
            .label(),
            "fish"
        );
        assert_eq!(SessionActivity::default().label(), "");
        // Empty fields encode to the 3-byte minimum and decode back.
        let empty = encode_session_activity(&SessionActivity::default());
        assert_eq!(empty.payload, vec![1, 0, 0]);
        assert_eq!(decode_session_activity(&empty.payload).unwrap(), SessionActivity::default());
        // Truncation at every cut, trailing bytes, and a future fmt are rejected.
        for cut in 0..cap.payload.len() {
            assert!(decode_session_activity(&cap.payload[..cut]).is_err(), "cut={cut}");
        }
        let mut trailing = cap.payload.clone();
        trailing.push(0);
        assert!(decode_session_activity(&trailing).is_err());
        let mut future = cap.payload.clone();
        future[0] = 2;
        assert!(decode_session_activity(&future).is_err());
        // Over-long fields are clamped on a char boundary, never split.
        let long = SessionActivity {
            process: "é".repeat(100),
            title: String::new(),
        };
        let decoded = decode_session_activity(&encode_session_activity(&long).payload).unwrap();
        assert_eq!(decoded.process.len(), 128);
        assert_eq!(decoded.process.chars().count(), 64);
    }

    #[test]
    fn metrics_roundtrip_preserves_values_and_nan() {
        let fields = [0.5, f64::NAN, 12345.0, 3.0, 67890.0, 7.5, 250.0];
        let cap = encode_metrics(fields);
        assert_eq!(cap.id, CAP_METRICS);
        let got = decode_metrics(&cap.payload).unwrap();
        assert_eq!(got[0], 0.5);
        assert!(got[1].is_nan());
        assert_eq!(got[2], 12345.0);
        assert_eq!(got[3], 3.0);
        assert_eq!(got[4], 67890.0);
        assert_eq!(got[5], 7.5); // retransmit_rate
        assert_eq!(got[6], 250.0); // dump_vt_us
    }

    #[test]
    fn metrics_decode_rejects_bad_version_and_short_payload() {
        assert!(decode_metrics(&[]).is_none());
        assert!(decode_metrics(&[1]).is_none()); // old version (v1) rejected
        assert!(decode_metrics(&[METRICS_VERSION, 0, 0]).is_none()); // truncated body
    }

    #[test]
    fn roundtrip_with_trailing_body() {
        let caps = vec![
            Cap {
                id: CAP_PROTOCOL_VERSION,
                payload: vec![1],
            },
            Cap {
                id: CAP_EXIT_STATUS,
                payload: vec![],
            },
        ];
        let mut bytes = encode_table(&caps);
        bytes.extend_from_slice(b"BODY");
        let (got, used) = decode_table(&bytes).unwrap();
        assert_eq!(got, caps);
        assert_eq!(&bytes[used..], b"BODY");
    }

    #[test]
    fn unknown_ids_are_preserved_and_skippable() {
        // A future peer's entry must parse by length and not disturb
        // anything after it.
        let caps = vec![
            Cap {
                id: 199,
                payload: vec![9, 9, 9],
            },
            Cap {
                id: CAP_EXIT_STATUS,
                payload: vec![7],
            },
        ];
        let (got, _) = decode_table(&encode_table(&caps)).unwrap();
        assert_eq!(find(&got, CAP_EXIT_STATUS).unwrap().payload, vec![7]);
        assert_eq!(find(&got, 199).unwrap().payload.len(), 3);
        assert!(find(&got, 42).is_none());
    }

    #[test]
    fn malformed_tables_reject() {
        assert!(decode_table(&[]).is_err()); // no count
        assert!(decode_table(&[1]).is_err()); // count without entry
        assert!(decode_table(&[1, 5, 4, 0, 0]).is_err()); // len 4, 2 bytes
        assert!(decode_table(&[2, 0, 0]).is_err()); // second entry missing
    }

    #[test]
    fn empty_table_is_one_byte() {
        let (caps, used) = decode_table(&encode_table(&[])).unwrap();
        assert!(caps.is_empty());
        assert_eq!(used, 1);
    }

    #[test]
    fn kitty_keyboard_payload_decodes_and_masks() {
        // A valid 1-byte payload decodes to its low 5 bits.
        assert_eq!(decode_kitty_keyboard(&[0]), Some(0));
        assert_eq!(decode_kitty_keyboard(&[0b1_0001]), Some(0b1_0001));
        // Out-of-range high bits are masked off (RFC 0010 Security).
        assert_eq!(decode_kitty_keyboard(&[0xff]), Some(0x1f));
        // Absent / malformed (wrong length) ⇒ None (treated as unadvertised).
        assert_eq!(decode_kitty_keyboard(&[]), None);
        assert_eq!(decode_kitty_keyboard(&[1, 2]), None);
    }

    /// posh#194: the exit cause round-trips, labels itself, and an unknown
    /// kind (a newer origin) decodes to nothing rather than to a wrong cause.
    #[test]
    fn exit_cause_roundtrips_and_labels() {
        for end in [
            SessionEnd::Exited,
            SessionEnd::Killed,
            SessionEnd::Signaled(15),
            SessionEnd::Failed,
        ] {
            assert_eq!(decode_exit_cause(&encode_exit_cause(end)), Some(end));
        }
        assert_eq!(decode_exit_cause(&[]), None);
        assert_eq!(decode_exit_cause(&[9]), None);
        assert_eq!(decode_exit_cause(&[3]), None, "a signaled kind needs its number");
        // FDR 0020: every end states its numeric status, not only a shell exit.
        assert_eq!(SessionEnd::Exited.label(1), "ended (exit 1)");
        assert_eq!(SessionEnd::Exited.label(0), "ended (exit 0)");
        assert_eq!(SessionEnd::Killed.label(129), "killed (posh kill, status 129)");
        assert_eq!(SessionEnd::Signaled(15).label(143), "ended (daemon got SIGTERM, status 143)");
        assert_eq!(SessionEnd::Signaled(31).label(0), "ended (daemon got signal 31, status 0)");
        assert_eq!(SessionEnd::Failed.label(1), "ended (daemon failed, status 1)");
    }

    #[test]
    fn own_table_leads_with_protocol_version() {
        let t = own_table(&[Cap {
            id: CAP_EXIT_STATUS,
            payload: vec![],
        }]);
        assert_eq!(t[0].id, CAP_PROTOCOL_VERSION);
        assert_eq!(t[0].payload, vec![PROTOCOL_VERSION]);
        assert_eq!(t[1].id, CAP_EXIT_STATUS);
    }

    #[test]
    fn agent_data_single_chunk_roundtrips() {
        let caps = encode_agent_data(42, b"sign-request");
        assert_eq!(caps.len(), 1);
        assert_eq!(caps[0].id, CAP_AGENT_DATA);
        let (offset, bytes) = decode_agent_data(&caps[0].payload).unwrap();
        assert_eq!(offset, 42);
        assert_eq!(bytes, b"sign-request");
    }

    #[test]
    fn agent_data_splits_into_contiguous_chunks() {
        // A run past one entry's budget splits into ≤AGENT_DATA_MAX chunks
        // whose offsets chain contiguously from the base.
        let base = 1000u64;
        let data: Vec<u8> = (0..AGENT_DATA_MAX * 2 + 5).map(|i| i as u8).collect();
        let caps = encode_agent_data(base, &data);
        assert_eq!(caps.len(), 3); // 247 + 247 + 5

        let mut expected_offset = base;
        let mut reassembled = Vec::new();
        for cap in &caps {
            assert_eq!(cap.id, CAP_AGENT_DATA);
            assert!(cap.payload.len() - 8 <= AGENT_DATA_MAX);
            let (offset, bytes) = decode_agent_data(&cap.payload).unwrap();
            assert_eq!(offset, expected_offset, "offsets must be contiguous");
            expected_offset += bytes.len() as u64;
            reassembled.extend_from_slice(bytes);
        }
        assert_eq!(reassembled, data);
        assert_eq!(expected_offset, base + data.len() as u64);
    }

    #[test]
    fn agent_data_empty_run_emits_nothing() {
        assert!(encode_agent_data(7, b"").is_empty());
    }

    #[test]
    fn agent_data_caps_bounded_so_table_count_cannot_overflow() {
        // A pending tail far larger than one message can carry must NOT produce
        // more than MAX_AGENT_DATA_CAPS entries — otherwise the table's count:u8
        // overflows and silently corrupts the frame. The emitted prefix stays
        // contiguous from the base; the remainder rides a later message.
        let huge = vec![0u8; AGENT_DATA_MAX * (MAX_AGENT_DATA_CAPS + 50)];
        let caps = encode_agent_data(0, &huge);
        assert_eq!(caps.len(), MAX_AGENT_DATA_CAPS);
        // Whole table (agent data + a generous slack for other caps) fits a u8.
        assert!(caps.len() + 16 <= u8::MAX as usize);
        // The emitted entries are still a contiguous prefix from offset 0.
        let mut expected = 0u64;
        for cap in &caps {
            let (offset, bytes) = decode_agent_data(&cap.payload).unwrap();
            assert_eq!(offset, expected);
            expected += bytes.len() as u64;
        }
    }

    #[test]
    fn agent_data_chunk_holds_exactly_max() {
        let data = vec![0xcd; AGENT_DATA_MAX];
        let caps = encode_agent_data(0, &data);
        assert_eq!(caps.len(), 1);
        assert_eq!(caps[0].payload.len(), u8::MAX as usize); // 8 + 247, the cap budget
        let (_, bytes) = decode_agent_data(&caps[0].payload).unwrap();
        assert_eq!(bytes, &data[..]);
    }

    #[test]
    fn agent_ack_roundtrips() {
        let cap = encode_agent_ack(0xdead_beef_cafe);
        assert_eq!(cap.id, CAP_AGENT_ACK);
        assert_eq!(decode_agent_ack(&cap.payload).unwrap(), 0xdead_beef_cafe);
    }

    #[test]
    fn agent_payloads_reject_malformed() {
        assert!(decode_agent_data(&[0, 0, 0]).is_err()); // shorter than offset prefix
        assert!(decode_agent_ack(&[1, 2, 3]).is_err()); // not a u64
        assert!(decode_agent_ack(&[0; 9]).is_err()); // too long for a u64
    }

    #[test]
    fn find_all_returns_every_agent_data_in_order() {
        let mut table = vec![encode_agent_ack(5)];
        table.extend(encode_agent_data(0, &vec![1u8; AGENT_DATA_MAX + 10]));
        let datas: Vec<_> = find_all(&table, CAP_AGENT_DATA).collect();
        assert_eq!(datas.len(), 2);
        let (first_off, _) = decode_agent_data(&datas[0].payload).unwrap();
        let (second_off, _) = decode_agent_data(&datas[1].payload).unwrap();
        assert_eq!(first_off, 0);
        assert_eq!(second_off, AGENT_DATA_MAX as u64);
    }

    #[test]
    fn server_diag_roundtrips() {
        let d = ServerDiag {
            current_num: 0xdead_beef,
            acked_num: 0xdead_beed,
            term_gen: 9_001,
            outstanding: 3,
            pty_open: true,
            pid: 1_069_334,
            agent: None,
        };
        let cap = encode_server_diag(&d);
        assert_eq!(cap.id, CAP_DIAG);
        assert_eq!(cap.payload.len(), 33);
        assert_eq!(decode_server_diag(&cap.payload).unwrap(), d);
        // A pre-pid (29-byte) peer still decodes, with pid = 0.
        let old = decode_server_diag(&cap.payload[..29]).unwrap();
        assert_eq!(old.pid, 0);
        assert_eq!(old.current_num, d.current_num);
    }

    #[test]
    fn server_diag_v2_with_agent_roundtrips() {
        let d = ServerDiag {
            current_num: 7,
            acked_num: 6,
            term_gen: 50,
            outstanding: 1,
            pty_open: true,
            pid: 4242,
            agent: Some(AgentDiag {
                live_channels: 4,
                next_channel_id: 9,
                symlink_ok: true,
                bytes_sent: 4096,
                bytes_queued: 3000,
            }),
        };
        let cap = encode_server_diag(&d);
        assert_eq!(cap.payload.len(), 58);
        assert_eq!(decode_server_diag(&cap.payload).unwrap(), d);
        // A pre-counter (42-byte) peer still decodes; the counters read zero,
        // which is "nothing sent, nothing re-sent" and cannot be mistaken for a
        // measurement of zero overhead on a busy stream (posh#142).
        let old = decode_server_diag(&cap.payload[..42]).unwrap();
        let a = old.agent.unwrap();
        assert_eq!(a.live_channels, 4);
        assert_eq!((a.bytes_sent, a.bytes_queued), (0, 0));
        // The same diag without agent state encodes as a 33-byte payload (core +
        // pid) and decodes with `agent = None`.
        let no_agent = ServerDiag { agent: None, ..d };
        let cap_na = encode_server_diag(&no_agent);
        assert_eq!(cap_na.payload.len(), 33);
        let got_na = decode_server_diag(&cap_na.payload).unwrap();
        assert!(got_na.agent.is_none());
        assert_eq!(got_na.pid, 4242);
    }

    #[test]
    fn server_diag_pty_closed_roundtrips() {
        let d = ServerDiag {
            current_num: 1,
            acked_num: 1,
            term_gen: 0,
            outstanding: 0,
            pty_open: false,
            pid: 7,
            agent: None,
        };
        let got = decode_server_diag(&encode_server_diag(&d).payload).unwrap();
        assert!(!got.pty_open);
        assert_eq!(got, d);
    }

    #[test]
    fn server_diag_rejects_wrong_length() {
        // Valid lengths are 29/33/38/42/58 (core, +pid, +agent, +pid+agent,
        // +stream counters).
        for bad in [0usize, 28, 30, 34, 37, 39, 41, 43, 50, 57, 59] {
            assert!(
                decode_server_diag(&vec![0u8; bad]).is_err(),
                "len {bad} should be rejected"
            );
        }
        for ok in [29usize, 33, 38, 42, 58] {
            assert!(
                decode_server_diag(&vec![0u8; ok]).is_ok(),
                "len {ok} should decode"
            );
        }
    }

    #[test]
    fn server_diag_survives_table_roundtrip_with_trailing_body() {
        // It rides the ordinary caps table beside other entries, ahead of the
        // frame body, and parses back intact (experimental id, preserved).
        let d = ServerDiag {
            current_num: 42,
            acked_num: 40,
            term_gen: 100,
            outstanding: 2,
            pty_open: true,
            pid: 99,
            agent: None,
        };
        let table = own_table(&[encode_server_diag(&d)]);
        let mut bytes = encode_table(&table);
        bytes.extend_from_slice(b"BODY");
        let (got, used) = decode_table(&bytes).unwrap();
        assert_eq!(&bytes[used..], b"BODY");
        let cap = find(&got, CAP_DIAG).unwrap();
        assert_eq!(decode_server_diag(&cap.payload).unwrap(), d);
    }

    #[test]
    fn multiple_agent_data_caps_survive_table_roundtrip() {
        // The whole point of the chunked-TLV approach: agent data rides the
        // ordinary caps table with no body-format change. Two AGENT_DATA
        // entries plus an ack must encode and decode intact alongside a
        // trailing body.
        let mut table = own_table(&[Cap {
            id: CAP_AGENT_FORWARD,
            payload: vec![],
        }]);
        table.extend(encode_agent_data(100, &vec![7u8; AGENT_DATA_MAX + 1]));
        table.push(encode_agent_ack(100));

        let mut bytes = encode_table(&table);
        bytes.extend_from_slice(b"BODY");
        let (got, used) = decode_table(&bytes).unwrap();
        assert_eq!(&bytes[used..], b"BODY");

        assert!(find(&got, CAP_AGENT_FORWARD).is_some());
        assert_eq!(find_all(&got, CAP_AGENT_DATA).count(), 2);
        assert_eq!(decode_agent_ack(&find(&got, CAP_AGENT_ACK).unwrap().payload).unwrap(), 100);
    }

    #[test]
    fn session_kind_byte_roundtrip_and_unknown() {
        for k in [SessionKind::Anonymous, SessionKind::Named, SessionKind::System] {
            assert_eq!(SessionKind::from_byte(k.to_byte()), k);
        }
        assert_eq!(SessionKind::from_byte(0), SessionKind::Unknown);
        assert_eq!(SessionKind::from_byte(200), SessionKind::Unknown);
        assert_eq!(SessionKind::Unknown.to_byte(), 0);
    }

    #[test]
    fn session_kind_names_are_the_cli_and_json_spellings() {
        assert_eq!(SessionKind::Anonymous.as_str(), "anonymous");
        assert_eq!(SessionKind::Named.as_str(), "named");
        assert_eq!(SessionKind::System.as_str(), "system");
        assert_eq!(SessionKind::Unknown.as_str(), "unknown");
        assert_eq!(SessionKind::parse("anonymous"), Some(SessionKind::Anonymous));
        assert_eq!(SessionKind::parse("named"), Some(SessionKind::Named));
        assert_eq!(SessionKind::parse("system"), None, "system is reserved, not creatable");
        assert_eq!(SessionKind::parse("bogus"), None);
    }

    #[test]
    fn session_kind_cap_roundtrip_and_rejections() {
        for k in [SessionKind::Anonymous, SessionKind::Named, SessionKind::System] {
            let cap = encode_session_kind(k);
            assert_eq!(cap.id, CAP_SESSION_KIND);
            assert_eq!(cap.payload, vec![k.to_byte()]);
            assert_eq!(decode_session_kind(&cap.payload), Some(k));
        }
        assert_eq!(decode_session_kind(&[]), None);
        assert_eq!(decode_session_kind(&[1, 2]), None, "exactly one byte");
        assert_eq!(decode_session_kind(&[0]), Some(SessionKind::Unknown));
        assert_eq!(decode_session_kind(&[77]), Some(SessionKind::Unknown));
    }

    /// RFC 0016 takes the next free pair after `SESSION_KIND` (20). Pinned so
    /// a later allocation cannot silently collide with it.
    #[test]
    fn push_cmd_ids_are_the_next_free_pair() {
        assert_eq!(CAP_PUSH_CMD, 21);
        assert_eq!(CAP_PUSH_CMD_REQUEST, 22);
    }

    /// RFC 0016 §3: an 8-byte big-endian token; token 0 and a short payload
    /// are ignored; bytes after the token are a reserved command field that a
    /// reader which does not implement it ignores — and a sender never sends.
    #[test]
    fn push_cmd_request_token_roundtrips_and_rejects_bad_payloads() {
        let cap = encode_push_cmd_request(0x0123_4567_89ab_cdef);
        assert_eq!(cap.id, CAP_PUSH_CMD_REQUEST);
        assert_eq!(cap.payload.len(), 8, "a sender sends no reserved tail");
        assert_eq!(decode_push_cmd_request(&cap.payload), Some(0x0123_4567_89ab_cdef));
        assert_eq!(decode_push_cmd_request(&[]), None, "empty");
        assert_eq!(decode_push_cmd_request(&[1; 7]), None, "short");
        assert_eq!(decode_push_cmd_request(&[0; 8]), None, "token 0 is reserved");
        let mut tail = 9u64.to_be_bytes().to_vec();
        tail.extend_from_slice(b"future");
        assert_eq!(decode_push_cmd_request(&tail), Some(9), "the reserved tail is ignored");
    }

    /// RFC 0016 §2: the offer is an empty entry in both directions.
    #[test]
    fn push_cmd_offer_is_an_empty_entry() {
        let cap = encode_push_cmd();
        assert_eq!((cap.id, cap.payload.len()), (CAP_PUSH_CMD, 0));
    }

    /// posh#225 Stage 2 takes the next free id after push-cmd's pair.
    /// Pinned so a later allocation cannot silently collide with it.
    #[test]
    fn paced_id_is_the_next_free_after_push_cmd_request() {
        assert_eq!(CAP_PACED, 23);
    }

    /// RFC 0008 §3.2: a version byte, nothing else in v1.
    #[test]
    fn paced_entry_carries_its_version() {
        let cap = encode_paced();
        assert_eq!((cap.id, cap.payload.clone()), (CAP_PACED, vec![PACED_VERSION]));
        assert_eq!(decode_paced(&cap.payload), Some(PACED_VERSION));
    }

    /// Room to grow (Stage 3 appends the history ceiling): a reader takes
    /// the version byte and ignores what follows; an empty payload or
    /// version 0 is malformed, and a malformed entry means "not paced".
    #[test]
    fn paced_entry_tolerates_appended_fields_and_rejects_an_empty_one() {
        assert_eq!(decode_paced(&[2, 0xaa, 0xbb]), Some(2));
        assert_eq!(decode_paced(&[]), None);
        assert_eq!(decode_paced(&[0]), None);
    }

    /// RFC 0009 §3.1 (posh#225 Stage 4): the server entry is version,
    /// epoch, then two u64 LE fields — 18 bytes in v1.
    #[test]
    fn scrollback2_extent_roundtrips() {
        assert_eq!(CAP_SCROLLBACK2_EXTENT, 24);
        let x = Scrollback2Extent {
            epoch: 7,
            avail_rows: u64::MAX,
            evicted_upto: 0,
        };
        let cap = encode_scrollback2_extent(&x);
        assert_eq!(cap.id, CAP_SCROLLBACK2_EXTENT);
        assert_eq!(cap.payload.len(), 18);
        assert_eq!(&cap.payload[..2], &[SCROLLBACK2_EXTENT_VERSION, 7]);
        assert_eq!(decode_scrollback2_extent(&cap.payload), Some(x));
        let y = Scrollback2Extent {
            epoch: 1,
            avail_rows: 1_000,
            evicted_upto: 950,
        };
        assert_eq!(decode_scrollback2_extent(&encode_scrollback2_extent(&y).payload), Some(y));
    }

    /// Later versions append: a reader ignores what follows the v1 fields,
    /// and a short payload or version 0 is malformed (the entry is ignored).
    #[test]
    fn scrollback2_extent_ignores_trailing_bytes_and_rejects_short_or_version_0() {
        let x = Scrollback2Extent {
            epoch: 3,
            avail_rows: 40,
            evicted_upto: 12,
        };
        let mut long = encode_scrollback2_extent(&x).payload;
        long.extend_from_slice(&[0xaa, 0xbb, 0xcc]);
        assert_eq!(decode_scrollback2_extent(&long), Some(x));
        let full = encode_scrollback2_extent(&x).payload;
        assert_eq!(decode_scrollback2_extent(&full[..17]), None);
        let mut v0 = full.clone();
        v0[0] = 0;
        assert_eq!(decode_scrollback2_extent(&v0), None);
        assert_eq!(decode_scrollback2_extent(&[]), None);
    }

    /// The client half is a version byte asking for the extent, read as
    /// `decode_paced` reads its entry.
    #[test]
    fn the_extent_request_is_a_version_byte() {
        let cap = encode_scrollback2_extent_request();
        assert_eq!((cap.id, cap.payload), (CAP_SCROLLBACK2_EXTENT, vec![1]));
        assert_eq!(decode_scrollback2_extent_request(&[1, 9]), Some(1));
        assert_eq!(decode_scrollback2_extent_request(&[]), None);
        assert_eq!(decode_scrollback2_extent_request(&[0]), None);
    }

    /// Why id 24 exists rather than a longer id-10 server entry: an old
    /// viewport reads that entry exact-length, so a grown one would stop it
    /// adopting epochs.
    #[test]
    fn the_scrollback2_ack_decoder_is_exact_length() {
        assert!(decode_scrollback2_ack(&[0x02, 1, 0]).is_err());
        assert_eq!(decode_scrollback2_ack(&[0x02, 1]).unwrap(), 1);
    }
}
