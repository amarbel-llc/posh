//! The per-destination local mux endpoint (M1, agent-only): destination
//! keys, the hardened `<base>/mux/` socket directory, and the client id the
//! remote side names in the FDR 0014 election.
//!
//! Design: docs/plans/2026-07-28-connection-mux-endpoint-design.md ("Keying
//! and placement", "Remote side"). This file carries Tasks 1 and 3 of
//! docs/plans/2026-07-28-mux-endpoint-m1-impl.md — the pure helpers, the
//! refcount/linger state machine, the zmx-style IPC protocol, and the
//! double-forked daemon owning the agent-only connection; client
//! integration (Task 4) consumes [`run_daemon`].

use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

use crate::remote::agent::{AgentChannelMux, AgentClient};
use crate::remote::caps;
use crate::remote::channel;
use crate::remote::datagram::{Connection, Family};
use crate::remote::endpoint_name;
use crate::remote::forward;
use crate::remote::sync::{self, AgentRecord, RecordKind, HEARTBEAT_INTERVAL};
use crate::util::{self, now_ms, Result};

/// Canonicalized, filesystem-safe destination key: `user@host` + address
/// family + port range (#54), rendered as a slug safe to embed in
/// `mux/<key>.sock`. The host is case-folded; an explicit user is prefixed
/// `user@`-style with the joiner rendered slug-safe; the family suffix
/// appears only for an explicit `-4`/`-6`, the port-range suffix only when a
/// non-default range was given — so the common invocation stays a bare
/// hostname slug.
pub fn dest_key(user: Option<&str>, host: &str, family: Family, port_range: Option<&str>) -> String {
    let mut key = String::new();
    if let Some(user) = user {
        // `user@host` with the `@` joiner rendered slug-safe (its mapped
        // byte). The default (no user) carries no marker, so the common key
        // stays the bare host slug.
        key.push_str(&sanitize_id(user));
        key.push('-');
    }
    key.push_str(&sanitize_id(&host.to_lowercase()));
    match family {
        Family::Auto => {}
        Family::Inet => key.push_str("-4"),
        Family::Inet6 => key.push_str("-6"),
    }
    if let Some(range) = port_range {
        key.push('-');
        key.push_str(&sanitize_id(range));
    }
    key
}

/// The endpoint key for a typed `[user@]host` (posh#293): the canonical
/// identity (user, fully qualified name, port, a digest of the settings that
/// change where or how the connection goes) when `ssh -G` and the system
/// resolver answer within [`endpoint_name::LOOKUP_BOUND`], so every spelling
/// of one machine shares one endpoint; otherwise the typed name, exactly as
/// before — doubt splits, never merges. Family and port range suffix both.
pub fn endpoint_key(dest: &str, family: Family, port_range: Option<&str>) -> String {
    let canon = endpoint_name::lookup_cached(dest);
    endpoint_key_from(dest, canon.as_ref(), family, port_range)
}

/// The pure assembly behind [`endpoint_key`].
fn endpoint_key_from(
    dest: &str,
    canon: Option<&endpoint_name::Canon>,
    family: Family,
    port_range: Option<&str>,
) -> String {
    match canon {
        Some(c) => dest_key(Some(&c.user), &c.host_slug(), family, port_range),
        None => {
            let (user, host) = split_dest(dest);
            dest_key(user, host, family, port_range)
        }
    }
}

/// `<base>/mux/` under the same base-dir resolution as session sockets
/// (`POSH_DIR > XDG_RUNTIME_DIR/posh > TMPDIR/posh-{uid} > /tmp/posh-{uid}`),
/// created 0700 and hardened with the shared #7 check (self-owned,
/// symlink-rejecting) exactly like `<base>/agent/`.
pub fn mux_dir() -> Result<PathBuf> {
    mux_dir_at(&crate::session::socket_base_from_env())
}

/// `<base>/mux/<key>.sock` — the endpoint socket for a destination key.
pub fn mux_socket_path(key: &str) -> Result<PathBuf> {
    Ok(mux_socket_path_in(&mux_dir()?, key))
}

/// The join behind [`mux_socket_path`], pure so tests pin the path shape
/// without touching the env-resolved base.
fn mux_socket_path_in(dir: &Path, key: &str) -> PathBuf {
    dir.join(format!("{key}.sock"))
}

/// The client id the remote `posh-server agent` binds
/// `agent/mux-<client-id>.sock` under and the FDR 0014 election names: the
/// sanitized local hostname, overridable via `POSH_CLIENT_ID` for the
/// shared-hostname pathological case (design doc "Remote side"). The override
/// is sanitized too — the id lands in remote socket names either way.
pub fn client_id() -> String {
    match std::env::var("POSH_CLIENT_ID") {
        Ok(id) if !id.is_empty() => sanitize_id(&id),
        _ => sanitize_id(&hostname()),
    }
}

/// The promoted `POSH_MUX` gate (FDR 0014 stable bar): the per-destination
/// mux endpoint is DEFAULT ON; `POSH_MUX=0` (or `false`/`off`/`no`) is the
/// rollback switch — off means no mux spawn and sessions keep their own
/// forwarding, byte-identical to the pre-M1 bootstrap. The off-switch shape
/// is the shared [`util::parse_default_on_gate`], the same contract as
/// `POSH_SESSION_FRAMES`. On ensure failure the invocation falls back to
/// per-connection forwarding ([`apply_mux_gate`]), so default-on never
/// strands the user agentless.
fn parse_mux_gate(value: Option<&str>) -> bool {
    util::parse_default_on_gate(value)
}

/// Reads the [`parse_mux_gate`] decision from the environment.
pub fn mux_selected() -> bool {
    parse_mux_gate(std::env::var("POSH_MUX").ok().as_deref())
}

/// The M2 session-sharing gate: DEFAULT ON since 2026-09-03 — the "later
/// dated decision" of the 2026-08-05 rollout arc, promoted after the opt-in
/// soak (the #156 fallback-warning instrumentation and the posh#162
/// reconnect were its watchdogs). `POSH_MUX_SESSIONS=0` (or `false`/`off`/
/// `no`) is the rollback switch — the shared [`util::parse_default_on_gate`]
/// off-switch shape, same contract as `POSH_MUX`. On, a `host:session`
/// attach rides the mux daemon's connection as a session channel; any
/// failure (endpoint unreachable, channel refused, an older remote) falls
/// back to a per-invocation connection with a one-line warning, so
/// default-on never strands an attach. Off keeps the per-invocation relay
/// attach byte-identical.
pub fn mux_sessions_selected() -> bool {
    util::parse_default_on_gate(std::env::var("POSH_MUX_SESSIONS").ok().as_deref())
}

/// `POSH_MUX_EAGER_OPEN` (posh#284, default on): the endpoint sends a
/// session's newest queued message right after each OPEN, so the remote
/// links the session one round trip sooner. `0` holds every message until
/// the remote confirms the OPEN, as before.
fn eager_open_from(value: Option<&str>) -> bool {
    util::parse_default_on_gate(value)
}

/// How soon after the first OPEN its copy goes (posh#284 finding 3a): a
/// 20 % loss on one send becomes about 4 % on the pair.
const FIRST_OPEN_COPY_MS: u64 = 75;

/// The wait before the next OPEN send, given how many went already: the
/// first OPEN's copy follows it closely when fast establish is on, every
/// later retransmit keeps the RTO cadence.
fn open_resend_interval(open_sends: u32, rto: u64, fast_establish: bool) -> u64 {
    if fast_establish && open_sends == 1 {
        FIRST_OPEN_COPY_MS
    } else {
        rto
    }
}

/// Maps every byte outside `[A-Za-z0-9._-]` to `-`. The one sanitizer behind
/// both [`dest_key`] and [`client_id`], pure so it is testable without env
/// mutation.
fn sanitize_id(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-' => b as char,
            _ => '-',
        })
        .collect()
}

/// [`mux_dir`] under an explicit base (the seam tests use with a tempdir):
/// validates the base like `agent/` does, creates `mux/` 0700, validates the
/// leaf private + self-owned. Reuses `session::validate_session_dir` — the
/// same hardening helper `AgentEndpoint::build` uses; no duplicate checks.
fn mux_dir_at(base: &Path) -> Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;

    let uid = util::uid();
    // The base itself must be a real, self-owned dir (no symlink redirect);
    // it may be group-readable like any /tmp intermediate. github #7.
    crate::session::validate_session_dir(base, uid, false)?;
    let dir = base.join("mux");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    // The leaf that holds the mux sockets must be private + self-owned —
    // reject an attacker-planted dir or a symlink. github #7.
    crate::session::validate_session_dir(&dir, uid, true)?;
    Ok(dir)
}

// ---------------------------------------------------------------------------
// The refcount/linger state machine (M1 Task 3 of
// docs/plans/2026-07-28-mux-endpoint-m1-impl.md). Pure and virtual-time
// (`now: u64` ms), so ref/unref/linger transitions are unit-tested without a
// daemon, a socket, or a clock.

/// Default linger after the last session unref: 1 h, by the operator's
/// ruling r-0a05fb on posh#291 (2026-12-29), so a new window on a very lossy
/// link rides the running endpoint instead of paying a fresh ssh. It was
/// 60 s (design doc "Lifecycle", 2026-07-28) to stay conservative until
/// rekey (posh#145); the ruling raises it before rekey, knowingly.
pub const DEFAULT_LINGER_MS: u64 = 3_600_000;

/// The spawn grace: the orphan deadline armed at construction is at least
/// this long, independent of the linger window. `POSH_MUX_PERSIST=0` means
/// "exit the moment the last session ref drops" — it must NOT mean the
/// daemon exits before its spawner's FIRST ref can land (the deferred-accept
/// loop structure guarantees a freshly accepted conn's ref arrives an
/// iteration after the accept, so a zero orphan deadline would always win).
pub const SPAWN_GRACE_MS: u64 = 5_000;

/// `POSH_MUX_PERSIST` in SECONDS (the `POSH_SERVER_*_TMOUT` / ssh
/// ControlPersist convention), converted to the internal ms clock. `0`
/// disables lingering; unset/unparsable falls back to the 1 h default.
pub fn linger_ms_from_env() -> u64 {
    parse_linger_ms(std::env::var("POSH_MUX_PERSIST").ok().as_deref())
}

/// The pure predicate behind [`linger_ms_from_env`], testable without env
/// mutation.
fn parse_linger_ms(value: Option<&str>) -> u64 {
    match value.map(str::trim).and_then(|v| v.parse::<u64>().ok()) {
        Some(secs) => secs.saturating_mul(1000),
        None => DEFAULT_LINGER_MS,
    }
}

/// The FDR 0014 M1 policy machine: the count of live local session
/// invocations holding a `MuxSessionRef` gates agent serviceability
/// (`refs > 0`), and unref-to-zero arms the linger clock — the endpoint keeps
/// the connection (agent service OFF) for `linger_ms`, then
/// [`should_exit`](Self::should_exit) signals shutdown. Construction arms an
/// orphan deadline of at least [`SPAWN_GRACE_MS`] — so a daemon whose
/// spawner dies before its first ref exits instead of idling forever,
/// without a zero linger racing the spawner's own first ref; the normal
/// first ref cancels it, and `linger_ms` alone governs every post-unref
/// window.
pub struct MuxState {
    refs: usize,
    /// Forward holds (FDR 0023): invocations whose `-L` listeners this
    /// endpoint owns. A hold keeps the endpoint and its connection alive
    /// exactly as a ref does, and is deliberately NOT a ref: it never makes
    /// agent channels serviceable, so `posh -N -L` left running does not
    /// expose the agent with no session attached.
    holds: usize,
    /// The keep (FDR 0014, posh#273): `posh agent keep` holds agent service
    /// on with no window open until this WALL-CLOCK moment (unix ms), so a
    /// client host that sleeps does not stretch it. Not tied to any IPC
    /// connection: the verb sets it and exits.
    keep_until: Option<u64>,
    /// The same end on the monotonic clock: the keep ends at whichever
    /// comes first, so a wall clock stepped back cannot stretch it either.
    keep_until_mono: Option<u64>,
    linger_ms: u64,
    /// `Some(deadline)` exactly while `refs == 0 && holds == 0` and no keep
    /// is set (the linger window).
    linger_deadline: Option<u64>,
}

impl MuxState {
    pub fn new(linger_ms: u64, now: u64) -> MuxState {
        MuxState {
            refs: 0,
            holds: 0,
            keep_until: None,
            keep_until_mono: None,
            linger_ms,
            linger_deadline: Some(now.saturating_add(linger_ms.max(SPAWN_GRACE_MS))),
        }
    }

    /// `posh agent keep`: serve for `duration_ms` from now — `now` on the
    /// monotonic clock, `now_wall` on the wall clock (unix ms) — replacing
    /// any earlier keep; the linger is cancelled while it lasts. Returns the
    /// wall-clock end.
    pub fn set_keep(&mut self, duration_ms: u64, now: u64, now_wall: u64) -> u64 {
        let until = now_wall.saturating_add(duration_ms);
        self.keep_until = Some(until);
        self.keep_until_mono = Some(now.saturating_add(duration_ms));
        self.linger_deadline = None;
        until
    }

    /// Ends the keep (`off`, or its time ran out), arming the linger from
    /// `now` when nothing else holds the endpoint. Whether one was set.
    pub fn end_keep(&mut self, now: u64) -> bool {
        let had = self.keep_until.take().is_some();
        self.keep_until_mono = None;
        self.arm_linger_if_unclaimed(now);
        had
    }

    pub fn keep_until(&self) -> Option<u64> {
        self.keep_until
    }

    /// Whether the keep's time has run out, by either clock: the wall
    /// clock (a sleeping host does not stretch it) or the monotonic one (a
    /// wall clock stepped back does not either).
    pub fn keep_due(&self, now: u64, now_wall: u64) -> bool {
        self.keep_until.is_some_and(|t| now_wall >= t)
            || self.keep_until_mono.is_some_and(|t| now >= t)
    }

    /// A `MuxSessionRef` landed: agent service on, linger cancelled.
    pub fn add_ref(&mut self) {
        self.refs += 1;
        self.linger_deadline = None;
    }

    /// A ref dropped (explicitly or by its IPC connection closing). Reaching
    /// zero turns agent service off, and starts the linger window from `now`
    /// unless a forward hold still keeps the endpoint.
    pub fn unref(&mut self, now: u64) {
        self.refs = self.refs.saturating_sub(1);
        self.arm_linger_if_unclaimed(now);
    }

    /// A forward registration landed: linger cancelled, agent service
    /// untouched.
    pub fn add_hold(&mut self) {
        self.holds += 1;
        self.linger_deadline = None;
    }

    /// A forward registration ended (its IPC connection closed).
    pub fn unhold(&mut self, now: u64) {
        self.holds = self.holds.saturating_sub(1);
        self.arm_linger_if_unclaimed(now);
    }

    fn arm_linger_if_unclaimed(&mut self, now: u64) {
        if self.refs == 0
            && self.holds == 0
            && self.keep_until.is_none()
            && self.linger_deadline.is_none()
        {
            self.linger_deadline = Some(now.saturating_add(self.linger_ms));
        }
    }

    pub fn refs(&self) -> usize {
        self.refs
    }

    pub fn holds(&self) -> usize {
        self.holds
    }

    /// The FDR 0014 gate: agent channels are serviced iff a session ref is
    /// held or the operator's keep is set. Enforced client-side — the side
    /// whose agent is exposed.
    pub fn serviceable(&self) -> bool {
        self.refs > 0 || self.keep_until.is_some()
    }

    /// Whether the linger clock is armed (refs == 0, window not yet checked).
    pub fn lingering(&self) -> bool {
        self.linger_deadline.is_some()
    }

    /// The shutdown signal: unreferenced and the linger window has elapsed.
    /// With `linger_ms == 0` this is true the moment the last ref drops.
    pub fn should_exit(&self, now: u64) -> bool {
        self.linger_deadline.is_some_and(|d| now >= d)
    }

    /// The next wall-clock moment the daemon loop must wake for (the linger
    /// expiry), for folding into its poll deadline. `None` while referenced.
    pub fn next_deadline(&self) -> Option<u64> {
        self.linger_deadline
    }
}

/// `posh agent keep HOST` with no duration: the operator's 8 h (posh#273).
pub const DEFAULT_KEEP_MS: u64 = 8 * 3_600_000;

/// The longest keep one command sets (FDR 0014): it catches a typo such as
/// `800h`; any keep can be renewed.
pub const MAX_KEEP_MS: u64 = 7 * 86_400_000;

/// A keep DURATION: one or more number-unit pairs, units `s` `m` `h` `d`
/// (`90m`, `1h30m`). A bare number is refused, as an ambiguous unit is;
/// so are zero and anything past [`MAX_KEEP_MS`].
pub fn parse_keep_duration(text: &str) -> std::result::Result<u64, String> {
    let refuse = || {
        format!("{text:?} is not a keep duration: give a number and a unit, s, m, h or d (90m, 8h, 1h30m), at most 7d")
    };
    let mut total: u64 = 0;
    let mut digits = String::new();
    for ch in text.chars() {
        if ch.is_ascii_digit() {
            digits.push(ch);
            continue;
        }
        let unit_ms: u64 = match ch {
            's' => 1_000,
            'm' => 60_000,
            'h' => 3_600_000,
            'd' => 86_400_000,
            _ => return Err(refuse()),
        };
        let n: u64 = digits.parse().map_err(|_| refuse())?;
        digits.clear();
        total = n
            .checked_mul(unit_ms)
            .and_then(|ms| total.checked_add(ms))
            .ok_or_else(refuse)?;
    }
    if !digits.is_empty() || total == 0 || total > MAX_KEEP_MS {
        return Err(refuse());
    }
    Ok(total)
}

/// `MuxTag::Keep` payload: how long to keep from now, in ms; `0` ends the
/// keep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeepRequest {
    pub duration_ms: u64,
}

impl KeepRequest {
    pub fn encode(&self) -> Vec<u8> {
        self.duration_ms.to_le_bytes().to_vec()
    }

    pub fn decode(payload: &[u8]) -> Option<KeepRequest> {
        let bytes: [u8; 8] = payload.try_into().ok()?;
        Some(KeepRequest {
            duration_ms: u64::from_le_bytes(bytes),
        })
    }
}

/// `MuxTag::KeepAck` payload: a kind byte, then the kind's fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeepAck {
    /// Kind 0: kept until this wall-clock moment (unix ms, u64 LE).
    Kept { until_ms: u64 },
    /// Kind 1: `off` done; a byte, 1 when a keep was set.
    Ended { was_kept: bool },
    /// Kind 2: nothing kept; why, in UTF-8.
    Refused { text: String },
}

impl KeepAck {
    pub fn encode(&self) -> Vec<u8> {
        match self {
            KeepAck::Kept { until_ms } => {
                let mut out = vec![0];
                out.extend_from_slice(&until_ms.to_le_bytes());
                out
            }
            KeepAck::Ended { was_kept } => vec![1, u8::from(*was_kept)],
            KeepAck::Refused { text } => {
                let mut out = vec![2];
                out.extend_from_slice(text.as_bytes());
                out
            }
        }
    }

    pub fn decode(payload: &[u8]) -> Option<KeepAck> {
        let (kind, rest) = payload.split_first()?;
        match *kind {
            0 => Some(KeepAck::Kept {
                until_ms: u64::from_le_bytes(rest.try_into().ok()?),
            }),
            1 => match rest {
                [b] => Some(KeepAck::Ended { was_kept: *b != 0 }),
                _ => None,
            },
            2 => Some(KeepAck::Refused {
                text: String::from_utf8_lossy(rest).into_owned(),
            }),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// The mux IPC protocol (M1 Task 3, design doc "IPC"): zmx-style framing —
// 1-byte tag + u32 LE payload length, the session/ipc.rs style — but in the
// mux socket's OWN tag space. Bounds-checked decodes throughout (RFC 0008
// security rules); same-uid IPC under the hardened mux/ dir.

/// The compile-time protocol/version stamp the RFC 0011 §6 endpoint rule
/// keys on: `"mux2/"` (the mux IPC protocol generation) + the §2 channel
/// envelope version this build speaks ([`channel::VER_1`], pinned by test).
/// A client seeing a different stamp in the `MuxHelloAck` MUST start a fresh
/// socket-name variant and let this endpoint drain — never negotiate down.
///
/// Generation 2: [`MuxHelloAck::source`] became optional, because an
/// endpoint may now carry ONLY M2 session channels (a forwarding-off
/// attach). The generation, not the envelope version, moved — the §2 wire
/// is untouched. The bump matters in BOTH directions and §6 handles each
/// with the variant socket rather than negotiation: a gen-1 invocation
/// reaching a session-only endpoint would claim a ref and expect agent
/// forwarding that every OPEN answers FAIL, and a gen-2 invocation reaching
/// a gen-1 daemon cannot tell "agentless" from "empty path". Each starts its
/// own `<key>.<stamp>` endpoint instead.
pub const MUX_PROTO_STAMP: &str = "mux2/1";

/// Upper bound on one mux IPC frame's payload. Legitimate payloads are a
/// stamp + a few scalars (well under 1 KiB); the bound stops a hostile or
/// confused peer from driving unbounded buffering via a huge length header.
/// M1's control-only protocol fit in 4 KiB; M2's `SessionFrame`/`SessionMsg`
/// carry whole encoded `ServerFrame`/`ClientMessage` bodies (a Full keyframe
/// of a large terminal runs to hundreds of KiB). Same-uid IPC under a
/// hardened dir, so the bound is a sanity cap against a corrupt length
/// prefix, not a security budget.
const MUX_MAX_FRAME_LEN: usize = 4 * 1024 * 1024;

/// Tags in the mux socket's own space (deliberately NOT `session/ipc::Tag`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MuxTag {
    /// Client → mux: `MuxHello` (version stamp + pid). First verb on a conn.
    Hello = 0,
    /// Mux → client: `MuxHelloAck` (stamp, connection state, destination key).
    HelloAck = 1,
    /// Client → mux: register this invocation as a live local session for the
    /// destination (the FDR 0014 M1 policy input). At most one ref per IPC
    /// connection; the ref drops automatically when the connection closes, so
    /// a crashed client can never pin serviceability (no pid probing).
    SessionRef = 2,
    /// Client → mux: request the one-line debug summary (FDR 0007 surface).
    Status = 3,
    /// Mux → client: the summary line (UTF-8).
    StatusReply = 4,
    /// Mux → client: the `SessionRef` was registered. The confirmation the
    /// client BLOCKS on before surrendering its per-connection forwarding —
    /// a ref the daemon never acked is an error, not a silent success
    /// (apply_mux_gate's fallback keys on exactly this).
    RefAck = 5,
    /// Client → mux (M2): open a session channel to the RFC 0001 target
    /// (UTF-8, whole payload). Implies this conn's session ref.
    SessionOpen = 6,
    /// Mux → client (M2): [`MuxSessionOpenAck`] — the granted wire-channel
    /// ordinal, or a refusal reason (on which the client falls back to a
    /// per-invocation connection).
    SessionOpenAck = 7,
    /// Client → mux (M2): one encoded `ClientMessage`, opaque to the mux —
    /// relayed verbatim onto this conn's wire session channel.
    SessionMsg = 8,
    /// Mux → client (M2): [`MuxSessionFrame`] — the connection's live
    /// `srtt_ms` (u32 LE; the prediction engine's trigger, which the
    /// foreground process no longer owns a UDP socket to measure) followed
    /// by one encoded `ServerFrame`, opaque (geometry, scrollback caps, and
    /// codec selection pass through untouched).
    SessionFrame = 9,
    /// Either direction (M2): [`MuxSessionClose`] — a local detach, or the
    /// wire channel's terminal surfacing (remote daemon exit; the payload
    /// carries the exit-status path's bytes). Dropping the IPC conn implies
    /// close.
    SessionClose = 10,
    /// Mux → client (FDR 0012 §3.1): the remote bridge re-homed this
    /// channel to another session, and the payload is that wire target
    /// (`[group/]session`, UTF-8). The daemon learns this from
    /// [`SESSION_WIRE_SWITCH`] and forwards it because the CLIENT process is
    /// the one that owns the FDR 0016 viewport bookkeeping — without this
    /// hop a roaming viewport's `current` stays frozen at whatever it
    /// attached to, and the session it was moved out of is never stacked.
    ///
    /// Additive: the frame buffer skips tags it does not know, so a client
    /// that predates this simply keeps today's behaviour and no
    /// [`MUX_PROTO_STAMP`] generation changes.
    SessionSwitched = 11,
    /// Client → mux (FDR 0023): listen for these `-L` forwards
    /// ([`forward::encode_specs`]) and carry their connections. At most one
    /// per IPC connection; the forwards live until the connection closes.
    /// Implies a forward HOLD on the endpoint, never a session ref.
    ///
    /// Additive like `SessionSwitched`: a daemon that predates it skips the
    /// tag and never acks, which the client reports as an endpoint too old
    /// to forward. No [`MUX_PROTO_STAMP`] generation changes.
    ForwardAdd = 12,
    /// Mux → client: [`ForwardAck`] — every listener is bound, or none is
    /// and the text says which address failed.
    ForwardAck = 13,
    /// Mux → client: one line about a forward for the user — a byte that is
    /// 1 when the forwards are gone for good (the invocation should exit),
    /// then UTF-8 text.
    ForwardNotice = 14,
    /// Client → mux (FDR 0014, posh#273): [`KeepRequest`] — keep agent
    /// service on for this long with no window open, or end the keep (0).
    /// Not tied to the connection: the keep outlives it. Additive like
    /// `ForwardAdd`: a daemon that predates it never acks, which the verb
    /// reports. No [`MUX_PROTO_STAMP`] generation changes.
    Keep = 15,
    /// Mux → client: [`KeepAck`].
    KeepAck = 16,
}

impl MuxTag {
    fn from_u8(b: u8) -> Option<MuxTag> {
        Some(match b {
            15 => MuxTag::Keep,
            16 => MuxTag::KeepAck,
            12 => MuxTag::ForwardAdd,
            13 => MuxTag::ForwardAck,
            14 => MuxTag::ForwardNotice,
            0 => MuxTag::Hello,
            1 => MuxTag::HelloAck,
            2 => MuxTag::SessionRef,
            3 => MuxTag::Status,
            4 => MuxTag::StatusReply,
            5 => MuxTag::RefAck,
            6 => MuxTag::SessionOpen,
            7 => MuxTag::SessionOpenAck,
            8 => MuxTag::SessionMsg,
            9 => MuxTag::SessionFrame,
            10 => MuxTag::SessionClose,
            11 => MuxTag::SessionSwitched,
            _ => return None,
        })
    }
}

pub fn encode_mux_frame(tag: MuxTag, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + payload.len());
    out.push(tag as u8);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// The mux tag space shares the session IPC's frame header and reassembler
/// (posh#153), with the tighter [`MUX_MAX_FRAME_LEN`] bound. Unknown tags are
/// skipped (forward compatibility); an oversize length errors so the conn is
/// dropped.
impl crate::session::ipc::FrameTag for MuxTag {
    const MAX_LEN: usize = MUX_MAX_FRAME_LEN;
    const LABEL: &'static str = "mux frame";
    fn from_tag_byte(b: u8) -> Option<MuxTag> {
        MuxTag::from_u8(b)
    }
}

pub type MuxFrame = crate::session::ipc::TaggedFrame<MuxTag>;

pub type MuxFrameBuffer = crate::session::ipc::TaggedFrameBuffer<MuxTag>;

/// `MuxTag::Hello` payload: `pid: u32 LE` + the sender's protocol stamp
/// (UTF-8, to end of payload).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MuxHello {
    pub pid: u32,
    pub stamp: String,
}

impl MuxHello {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(4 + self.stamp.len());
        out.extend_from_slice(&self.pid.to_le_bytes());
        out.extend_from_slice(self.stamp.as_bytes());
        out
    }

    pub fn decode(payload: &[u8]) -> Option<MuxHello> {
        if payload.len() < 4 {
            return None;
        }
        Some(MuxHello {
            pid: u32::from_le_bytes(payload[..4].try_into().ok()?),
            stamp: String::from_utf8_lossy(&payload[4..]).into_owned(),
        })
    }
}

/// The connection state a `MuxHelloAck` reports (design doc "IPC").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MuxConnState {
    /// The ssh bootstrap / UDP association is still coming up.
    Bootstrapping = 0,
    /// The enveloped agent-only connection is live.
    Connected = 1,
    /// Superseded (stamp mismatch) or winding down: serving no new refs.
    Draining = 2,
    /// The wire died after a successful bootstrap (probe verdict or resume
    /// gap, posh#162); the daemon is re-establishing it while still serving
    /// refs. Forwarding resumes on the next successful establish.
    Reconnecting = 3,
}

impl MuxConnState {
    fn from_u8(b: u8) -> Option<MuxConnState> {
        Some(match b {
            0 => MuxConnState::Bootstrapping,
            1 => MuxConnState::Connected,
            2 => MuxConnState::Draining,
            3 => MuxConnState::Reconnecting,
            _ => return None,
        })
    }

    fn label(self) -> &'static str {
        match self {
            MuxConnState::Bootstrapping => "bootstrapping",
            MuxConnState::Connected => "connected",
            MuxConnState::Draining => "draining",
            MuxConnState::Reconnecting => "reconnecting",
        }
    }
}

/// `MuxTag::HelloAck` payload: `state: u8`, `stamp_len: u16 LE`, the stamp,
/// `key_len: u16 LE`, the destination key (UTF-8), then the daemon's
/// resolved local agent-source path (OS bytes, to end of payload). The
/// source lets a joining invocation SEE which agent the endpoint actually
/// forwards — the daemon inherited its spawner's resolution, and a later
/// invocation resolving differently would otherwise diverge silently.
///
/// An EMPTY tail is `source: None` — a session-only endpoint, spawned by a
/// forwarding-off attach, which carries M2 session channels and answers
/// every agent OPEN with FAIL. An empty path is never a legitimate agent
/// source, so the tail stays unambiguous; [`MUX_PROTO_STAMP`] generation 2
/// keeps an older peer from reading the absence as one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MuxHelloAck {
    pub state: MuxConnState,
    pub stamp: String,
    pub key: String,
    pub source: Option<PathBuf>,
}

impl MuxHelloAck {
    pub fn encode(&self) -> Vec<u8> {
        use std::os::unix::ffi::OsStrExt;
        let stamp = self.stamp.as_bytes();
        let key = self.key.as_bytes();
        let source = self
            .source
            .as_ref()
            .map_or(&[][..], |s| s.as_os_str().as_bytes());
        let mut out = Vec::with_capacity(5 + stamp.len() + key.len() + source.len());
        out.push(self.state as u8);
        out.extend_from_slice(&(stamp.len() as u16).to_le_bytes());
        out.extend_from_slice(stamp);
        out.extend_from_slice(&(key.len() as u16).to_le_bytes());
        out.extend_from_slice(key);
        out.extend_from_slice(source);
        out
    }

    pub fn decode(payload: &[u8]) -> Option<MuxHelloAck> {
        use std::os::unix::ffi::OsStrExt;
        if payload.len() < 3 {
            return None;
        }
        let state = MuxConnState::from_u8(payload[0])?;
        let stamp_len = u16::from_le_bytes([payload[1], payload[2]]) as usize;
        let rest = &payload[3..];
        if stamp_len.saturating_add(2) > rest.len() {
            return None;
        }
        let stamp = &rest[..stamp_len];
        let rest = &rest[stamp_len..];
        let key_len = u16::from_le_bytes([rest[0], rest[1]]) as usize;
        let rest = &rest[2..];
        if key_len > rest.len() {
            return None;
        }
        let source = &rest[key_len..];
        Some(MuxHelloAck {
            state,
            stamp: String::from_utf8_lossy(stamp).into_owned(),
            key: String::from_utf8_lossy(&rest[..key_len]).into_owned(),
            // Empty tail = a session-only endpoint (no agent source).
            source: (!source.is_empty())
                .then(|| PathBuf::from(std::ffi::OsStr::from_bytes(source))),
        })
    }
}

/// `MuxTag::SessionOpenAck` payload (M2): `u8` granted flag, then either the
/// `u64 LE` wire-channel ordinal or a UTF-8 refusal reason (to end of
/// payload). A refusal is the client's cue to fall back to a per-invocation
/// connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MuxSessionOpenAck {
    Granted { ordinal: u64 },
    Refused { reason: String },
}

impl MuxSessionOpenAck {
    pub fn encode(&self) -> Vec<u8> {
        match self {
            MuxSessionOpenAck::Granted { ordinal } => {
                let mut out = Vec::with_capacity(9);
                out.push(1);
                out.extend_from_slice(&ordinal.to_le_bytes());
                out
            }
            MuxSessionOpenAck::Refused { reason } => {
                let mut out = Vec::with_capacity(1 + reason.len());
                out.push(0);
                out.extend_from_slice(reason.as_bytes());
                out
            }
        }
    }

    pub fn decode(payload: &[u8]) -> Option<MuxSessionOpenAck> {
        match payload.first()? {
            1 => {
                if payload.len() < 9 {
                    return None;
                }
                Some(MuxSessionOpenAck::Granted {
                    ordinal: u64::from_le_bytes(payload[1..9].try_into().ok()?),
                })
            }
            0 => Some(MuxSessionOpenAck::Refused {
                reason: String::from_utf8_lossy(&payload[1..]).into_owned(),
            }),
            _ => None,
        }
    }
}

/// `MuxTag::SessionFrame` payload (M2): `u32 LE srtt_ms` + the encoded
/// `ServerFrame` bytes, opaque to the mux. The srtt rides every frame so the
/// foreground client's prediction engine keeps its SRTT trigger without
/// owning the UDP socket.
pub fn encode_session_frame(srtt_ms: u32, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&srtt_ms.to_le_bytes());
    out.extend_from_slice(body);
    out
}

pub fn decode_session_frame(payload: &[u8]) -> Option<(u32, &[u8])> {
    if payload.len() < 4 {
        return None;
    }
    Some((
        u32::from_le_bytes(payload[..4].try_into().ok()?),
        &payload[4..],
    ))
}

/// `MuxTag::SessionClose` payload (M2): `u8` origin (0 = local detach,
/// 1 = the wire channel's remote terminal) + the exit-status path's bytes
/// (opaque, possibly empty).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MuxSessionClose {
    pub remote: bool,
    pub payload: Vec<u8>,
}

impl MuxSessionClose {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(1 + self.payload.len());
        out.push(self.remote as u8);
        out.extend_from_slice(&self.payload);
        out
    }

    pub fn decode(payload: &[u8]) -> Option<MuxSessionClose> {
        match payload.first()? {
            0 | 1 => Some(MuxSessionClose {
                remote: payload[0] == 1,
                payload: payload[1..].to_vec(),
            }),
            _ => None,
        }
    }
}

/// M2 wire micro-envelope: the first byte of every instruction on a
/// session-kind channel with ordinal >= 2 (ordinal 1 — `SESSION_CHANNEL` —
/// stays bare for the M1 heartbeat and the pre-M2 single-session wire).
/// RFC 0011 §3.3 requires the OPEN-bearing instruction to carry the
/// channel's binding parameters and a receiver to distinguish stragglers
/// from opens; datagrams reorder, so the marker cannot be positional.
pub(crate) const SESSION_WIRE_DATA: u8 = 0;
pub(crate) const SESSION_WIRE_OPEN: u8 = 1;
pub(crate) const SESSION_WIRE_CLOSE: u8 = 2;
/// Bridge → client (FDR 0012 §3.1 remote retarget): the channel's viewport
/// was switched to a new session (the daemon routed a `Tag::Switch` to the
/// bridge, which re-homed its `DaemonLink` in place). The body is the new
/// wire target (`[group/]session`). The client updates its stored
/// `IpcSession.target` so a LATER wire reconnect re-drives the OPEN with the
/// switched session, not the original — the client does NOT re-OPEN (the
/// bridge already re-homed). An old client skips the unknown micro-kind (the
/// `_ =>` forward-compat arm), so the switch still repaints; only
/// reconnect-after-switch survival is lost against an old peer.
pub(crate) const SESSION_WIRE_SWITCH: u8 = 3;

// The `SESSION_WIRE_OPEN` body codec (target + the `SessionResume` cursor) lives
// in `crate::remote::resume` (`encode_open`/`decode_open`) — the cursor is the
// single carrier of every offset a reattach must resume, so its wire form lives
// with the type. posh#162's frame-only resume is a legacy tail `decode_open`
// still accepts for skew with an old client.

/// How long an unconfirmed session OPEN retransmits (one send per RTO)
/// before the endpoint gives up and surfaces a remote close to the client
/// (which then falls back per-invocation). Generous: a cold remote daemon
/// spawn sits behind connect-or-create.
const SESSION_OPEN_RETRANSMITS_MAX: u32 = 60;

/// Best-effort close retransmits (the agent kind's TERM_RETRANSMITS shape);
/// the remote also reaps on connection silence, so this only shortens the
/// window.
const SESSION_CLOSE_RETRANSMITS: u32 = 4;

/// The local bound on session channels across one endpoint's IPC conns —
/// mirrors the remote peer's table bound so a refusal happens on the unix
/// hop, not a wire round-trip later.
const MAX_LOCAL_SESSION_CHANNELS: usize = 16;

/// One IPC conn's live session channel (M2): the wire channel it owns, the
/// open state (RFC 0011 §3.3 open-until-confirmed), and messages queued
/// while unconfirmed (they must not race the OPEN onto the wire — a data
/// instruction arriving on an unseen identifier is a straggler, not an
/// open).
struct IpcSession {
    chan: channel::ChannelId,
    target: Vec<u8>,
    confirmed: bool,
    queued: Vec<Vec<u8>>,
    open_sends: u32,
    last_open_send: Option<u64>,
    /// The resume cursor for this channel: every offset the re-driven OPEN must
    /// carry so the fresh remote endpoint CONTINUES, not restarts, each durable
    /// stream — the frame ceiling (posh#162; without it the reattach `Full`
    /// lands `frame_num < applied_num` and wedges), the daemon-applied input
    /// offset (without it the re-sent input tail is dropped as a gap), and the
    /// echo-ack offset (the `always` predictor's confirm boundary). Tracked from
    /// the acks on relayed frames; carried by `resume::encode_open`. See RFC
    /// 0008 §3.1 and `crate::remote::resume`.
    resume: crate::remote::resume::SessionResume,
}

/// A close owed to the wire after its IPC conn is gone (or detached):
/// retransmitted [`SESSION_CLOSE_RETRANSMITS`] times on the RTO cadence.
struct PendingClose {
    chan: channel::ChannelId,
    payload: Vec<u8>,
    sends: u32,
    last_send: Option<u64>,
}

/// The M2 verbs `process_ipc_conn` parses but cannot apply itself (they
/// need the wire connection, the allocator, and the routing table, all
/// owned by `mux_loop`).
enum MuxSessionVerb {
    Open(Vec<u8>),
    Msg(Vec<u8>),
    Close(Vec<u8>),
    /// FDR 0023: the `ForwardAdd` body (the listeners live in `mux_loop`).
    ForwardAdd(Vec<u8>),
    /// FDR 0014: the `Keep` body (ending a keep closes agent channels,
    /// which live in `mux_loop`).
    Keep(Vec<u8>),
}

/// `MuxTag::ForwardAck` payload: a status byte (0 = every listener bound,
/// 1 = none) and UTF-8 text — the bound addresses one per line, or the error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardAck {
    pub ok: bool,
    pub text: String,
}

impl ForwardAck {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = vec![u8::from(!self.ok)];
        out.extend_from_slice(self.text.as_bytes());
        out
    }

    pub fn decode(payload: &[u8]) -> Option<ForwardAck> {
        let (status, text) = payload.split_first()?;
        Some(ForwardAck {
            ok: *status == 0,
            text: String::from_utf8_lossy(text).into_owned(),
        })
    }
}

/// Sends one `ForwardNotice` to the IPC connection that owns a forward, and
/// records it in the daemon's log either way (a session invocation has no
/// surface to show it on — FDR 0023 Limitations).
fn send_forward_notice(conns: &mut [IpcConn], owner: u64, fatal: bool, text: &str) {
    util::log_write(if fatal { "warn" } else { "info" }, text);
    if let Some(c) = conns.iter_mut().find(|c| c.conn_id == owner) {
        let mut payload = vec![u8::from(fatal)];
        payload.extend_from_slice(text.as_bytes());
        let _ = send_mux_frame(c, MuxTag::ForwardNotice, &payload);
    }
}

/// What a client is told when the far end does not serve `forward` channels
/// (RFC 0017 §7): the build it runs, when that is known.
fn forward_unsupported_text(remote: Option<&caps::ServerIdent>) -> String {
    match remote {
        Some(id) => format!(
            "the remote host runs posh {}, which does not offer TCP forwarding (it predates posh#264, or POSH_TCP_FORWARD=0 is set there)",
            id.build()
        ),
        None => "the remote host does not offer TCP forwarding".to_string(),
    }
}

/// One accepted IPC connection: framing reassembly plus the per-conn
/// facts the daemon tracks — hello completed, whether this conn holds
/// the (at most one) session ref that auto-drops on close, a stable id
/// (routing survives Vec index shifts), and the M2 session channel.
struct IpcConn {
    stream: UnixStream,
    read_buf: MuxFrameBuffer,
    hello_ok: bool,
    holds_ref: bool,
    /// FDR 0023: this conn registered `-L` forwards and holds the endpoint
    /// for them (`MuxState::add_hold`); released when the conn closes.
    holds_forwards: bool,
    conn_id: u64,
    session: Option<IpcSession>,
    /// The client pid its `Hello` reported — attribution for the posh#161
    /// ref-lifecycle log lines (which invocation pinned the daemon alive).
    peer_pid: Option<u32>,
}

impl IpcConn {
    fn with_id(stream: UnixStream, conn_id: u64) -> IpcConn {
        IpcConn {
            stream,
            read_buf: MuxFrameBuffer::default(),
            hello_ok: false,
            holds_ref: false,
            holds_forwards: false,
            conn_id,
            session: None,
            peer_pid: None,
        }
    }
}

/// The per-iteration facts `MuxStatus` reports alongside the live
/// [`MuxState`]: destination key, connection state, peer address,
/// last-heard age, forwarded-channel count — plus the resolved local
/// agent-source path the `MuxHelloAck` reports.
struct MuxStatusCtx<'a> {
    key: &'a str,
    conn_state: MuxConnState,
    peer: Option<std::net::SocketAddr>,
    heard_age_ms: u64,
    channels: usize,
    /// `None` on a session-only endpoint — it forwards no agent, so
    /// `channels` is 0 for a reason no count can express.
    agent_source: Option<&'a Path>,
    /// The §9.2 congestion summary (`AgentChannelMux::congestion_summary`):
    /// live cwnd bytes, cumulative MD cuts, deepest backoff streak.
    congestion: (usize, u64, u32),
    /// RFC 0013 §3: the remote endpoint's identity, once its heartbeat
    /// answer landed — `mux ls`'s "what build is the far end" column.
    remote_ident: Option<&'a caps::ServerIdent>,
    /// Live M2 session channels riding this daemon's wire (confirmed or
    /// not) — the client-host mirror of the remote endpoint status line's
    /// `session_channels=`. Zero on a daemon that only carries agents,
    /// which is how "my terminals asked for mux sessions but none ride"
    /// reads from `mux ls` alone.
    session_channels: usize,
    /// FDR 0023: `-L` listeners this daemon owns, and the forward stream
    /// engine's counters (open connections, bytes each way).
    forwards: usize,
    forward_stats: forward::ForwardStats,
}

/// The `MuxStatus` one-liner (FDR 0007 dump surface): the daemon's OWN
/// build (`self=` — a long-lived daemon keeps running the code it was
/// spawned with, so "what's on disk" answers nothing about it), peer addr,
/// remote build, last-heard age, channel counts (agent + M2 session), the
/// agent source it forwards (`none` on a session-only endpoint), refs,
/// linger state, §9.2 congestion summary.
///
/// `agent=` is what separates a session-only endpoint from an agent
/// endpoint that merely has no live channels right now — `channels=0` reads
/// identically for both, so without it `mux ls --raw` cannot answer "is
/// agent forwarding even possible here".
fn status_line(ctx: &MuxStatusCtx, state: &MuxState) -> String {
    format!(
        "mux {key}: self={slf} state={cs} peer={peer} remote={remote} heard={heard}ms channels={ch} session_channels={sess} agent={agent} agent_service={svc} keep={keep} refs={refs} linger={linger} cwnd={cwnd} cuts={cuts} streak_hwm={hwm} holds={holds} forwards={fwd} fwd_channels={fwd_ch} fwd_tx={fwd_tx} fwd_rx={fwd_rx} fwd_retx={fwd_retx}",
        holds = state.holds(),
        fwd = ctx.forwards,
        fwd_ch = ctx.forward_stats.channels,
        fwd_tx = ctx.forward_stats.tx_bytes,
        fwd_rx = ctx.forward_stats.rx_bytes,
        fwd_retx = ctx.forward_stats.retx_bytes,
        key = ctx.key,
        slf = env!("POSH_BUILD"),
        cs = ctx.conn_state.label(),
        peer = ctx
            .peer
            .map_or_else(|| "none".to_string(), |a| a.to_string()),
        remote = ctx
            .remote_ident
            .map_or_else(|| "unknown".to_string(), |id| id.build()),
        heard = ctx.heard_age_ms,
        ch = ctx.channels,
        sess = ctx.session_channels,
        agent = ctx
            .agent_source
            .map_or_else(|| "none".to_string(), |p| p.display().to_string()),
        svc = agent_service(state, ctx.agent_source.is_some()).token(),
        keep = state
            .keep_until()
            .map_or_else(|| "none".to_string(), utc_ms_label),
        refs = state.refs(),
        linger = if state.lingering() { "armed" } else { "off" },
        cwnd = ctx.congestion.0,
        cuts = ctx.congestion.1,
        hwm = ctx.congestion.2,
    )
}

/// Writes one mux frame to a conn, reporting whether the conn is still good.
/// IPC replies are tiny (a stamp + scalars), so a short/failed write within
/// the retry budget just condemns the conn — no partial-write bookkeeping.
fn send_mux_frame(conn: &mut IpcConn, tag: MuxTag, payload: &[u8]) -> bool {
    let wire = encode_mux_frame(tag, payload);
    matches!(
        util::write_all_retry(conn.stream.as_raw_fd(), &wire, 100),
        Ok(n) if n == wire.len()
    )
}

/// Drains and processes one IPC connection: reads until `WouldBlock`, then
/// dispatches every complete frame. Returns whether the connection stays
/// open; `false` covers EOF, I/O errors, malformed frames, protocol-order
/// violations (a verb before `Hello`), and the §6 stamp mismatch — which is
/// first ANSWERED with our own stamp (so the client can tell and start a
/// fresh `<key>.<ver>` endpoint) and then rejected. The caller drops a dead
/// conn via [`drop_ipc_conn`], which releases its auto-unref ref.
fn process_ipc_conn(
    conn: &mut IpcConn,
    state: &mut MuxState,
    ctx: &MuxStatusCtx,
    verbs: &mut Vec<MuxSessionVerb>,
) -> bool {
    let fd = conn.stream.as_raw_fd();
    let mut open = true;
    loop {
        let mut tmp = [0u8; 1024];
        match util::read_fd(fd, &mut tmp) {
            Ok(0) => {
                open = false;
                break;
            }
            Ok(n) => conn.read_buf.feed(&tmp[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => {
                open = false;
                break;
            }
        }
    }
    loop {
        let frame = match conn.read_buf.next() {
            Ok(Some(frame)) => frame,
            Ok(None) => break,
            Err(_) => return false, // oversize/corrupt framing: drop the peer
        };
        match frame.tag {
            MuxTag::Hello => {
                let Some(hello) = MuxHello::decode(&frame.payload) else {
                    return false;
                };
                let ack = MuxHelloAck {
                    state: ctx.conn_state,
                    stamp: MUX_PROTO_STAMP.to_string(),
                    key: ctx.key.to_string(),
                    source: ctx.agent_source.map(Path::to_path_buf),
                };
                if !send_mux_frame(conn, MuxTag::HelloAck, &ack.encode()) {
                    return false;
                }
                if hello.stamp != MUX_PROTO_STAMP {
                    // RFC 0011 §6: never negotiate down. The ack above told
                    // the client OUR stamp; it starts a fresh endpoint and
                    // this conn is rejected.
                    util::log_write(
                        "warn",
                        &format!(
                            "rejecting mux hello with stamp {:?} (ours: {MUX_PROTO_STAMP}) pid={}",
                            hello.stamp, hello.pid
                        ),
                    );
                    return false;
                }
                conn.hello_ok = true;
                conn.peer_pid = Some(hello.pid);
            }
            MuxTag::SessionRef => {
                if !conn.hello_ok {
                    return false; // protocol order: Hello first
                }
                // Each accepted IPC conn carries at most one ref; a duplicate
                // is idempotent so a confused client cannot inflate the count.
                if !conn.holds_ref {
                    conn.holds_ref = true;
                    state.add_ref();
                    log_ref_change("+ipc-ref", conn.peer_pid, state);
                }
                // Confirm registration — the client blocks on this before
                // dropping its own forwarding. A duplicate is re-acked so a
                // waiting client never hangs on an idempotent ref.
                if !send_mux_frame(conn, MuxTag::RefAck, b"") {
                    return false;
                }
            }
            MuxTag::Status => {
                if !conn.hello_ok {
                    return false;
                }
                let line = status_line(ctx, state);
                if !send_mux_frame(conn, MuxTag::StatusReply, line.as_bytes()) {
                    return false;
                }
            }
            MuxTag::SessionOpen => {
                if !conn.hello_ok {
                    return false; // protocol order: Hello first
                }
                verbs.push(MuxSessionVerb::Open(frame.payload));
            }
            MuxTag::SessionMsg => {
                if !conn.hello_ok {
                    return false;
                }
                verbs.push(MuxSessionVerb::Msg(frame.payload));
            }
            MuxTag::SessionClose => {
                if !conn.hello_ok {
                    return false;
                }
                let payload = MuxSessionClose::decode(&frame.payload)
                    .map(|c| c.payload)
                    .unwrap_or_default();
                verbs.push(MuxSessionVerb::Close(payload));
            }
            MuxTag::ForwardAdd => {
                if !conn.hello_ok {
                    return false;
                }
                verbs.push(MuxSessionVerb::ForwardAdd(frame.payload));
            }
            MuxTag::Keep => {
                if !conn.hello_ok {
                    return false;
                }
                verbs.push(MuxSessionVerb::Keep(frame.payload));
            }
            // Mux → client verbs arriving FROM a peer: ignore, keep the conn.
            MuxTag::HelloAck | MuxTag::StatusReply | MuxTag::RefAck
            | MuxTag::SessionOpenAck | MuxTag::SessionFrame
            | MuxTag::SessionSwitched | MuxTag::ForwardAck
            | MuxTag::ForwardNotice | MuxTag::KeepAck => {}
        }
    }
    open
}

/// posh#161 observability: one log line per session-ref transition, so the
/// daemon log answers "which invocations pinned this daemon alive" and "when
/// did agent service actually stop" (refs=0 arms the linger with service off).
fn log_ref_change(action: &str, pid: Option<u32>, state: &MuxState) {
    util::log_write(
        "info",
        &format!(
            "refs {action} (pid={}): refs={} holds={} linger={}",
            pid.map_or_else(|| "?".to_string(), |p| p.to_string()),
            state.refs(),
            state.holds(),
            if state.lingering() { "armed" } else { "off" }
        ),
    );
}

/// What this endpoint does with the host's agent requests right now (the
/// FDR 0014 gate as one value): served only while a session ref is held or
/// a keep lasts, AND there is an agent to forward.
fn agent_service(state: &MuxState, forwards_agent: bool) -> caps::AgentService {
    if !forwards_agent {
        caps::AgentService::NoAgent
    } else if state.serviceable() {
        caps::AgentService::Serving
    } else {
        caps::AgentService::NoSession
    }
}

/// posh#273: the one log line per agent-service change, with the reason in
/// words — the line whose absence made "why did the host lose my agent"
/// unanswerable from this log.
fn agent_service_change_line(service: caps::AgentService, state: &MuxState) -> String {
    match service {
        caps::AgentService::Serving if state.refs() == 0 => format!(
            "agent service on: kept by `posh agent keep` until {}, with no posh session open",
            utc_ms_label(state.keep_until().unwrap_or_default())
        ),
        caps::AgentService::Serving => format!(
            "agent service on: a posh session to this host is open (refs={}){}",
            state.refs(),
            state
                .keep_until()
                .map_or_else(String::new, |t| format!("; kept until {}", utc_ms_label(t)))
        ),
        caps::AgentService::NoSession => format!(
            "agent service off: no posh session to this host is open (refs=0, holds={}); \
             the host's agent requests are refused from now on",
            state.holds()
        ),
        caps::AgentService::NoAgent => {
            "agent service off: this endpoint forwards no agent".to_string()
        }
    }
}

/// `2026-12-28T11:40:00Z` from wall-clock unix ms.
pub fn utc_ms_label(unix_ms: u64) -> String {
    crate::remote::agent_status::utc_label(unix_ms / 1000)
}

/// Applies one `Keep` request (FDR 0014): sets, replaces or ends the keep,
/// logs it with the asking pid, and returns the ack. A request this
/// endpoint cannot honour changes nothing.
fn apply_keep(
    state: &mut MuxState,
    request: Option<KeepRequest>,
    forwards_agent: bool,
    pid: Option<u32>,
    now: u64,
    now_wall: u64,
) -> KeepAck {
    let pid = pid.map_or_else(|| "?".to_string(), |p| p.to_string());
    let Some(KeepRequest { duration_ms }) = request else {
        return KeepAck::Refused {
            text: "malformed keep request".into(),
        };
    };
    if duration_ms == 0 {
        let was_kept = state.end_keep(now);
        if was_kept {
            util::log_write("info", &format!("agent keep ended: off was asked (pid={pid})"));
        }
        return KeepAck::Ended { was_kept };
    }
    if !forwards_agent {
        return KeepAck::Refused {
            text: "this endpoint forwards no agent (it was started without one), \
                   so there is nothing to keep"
                .into(),
        };
    }
    if duration_ms > MAX_KEEP_MS {
        return KeepAck::Refused {
            text: "a keep is at most 7d".into(),
        };
    }
    let until_ms = state.set_keep(duration_ms, now, now_wall);
    util::log_write(
        "info",
        &format!("agent keep set: until {} (asked by pid={pid})", utc_ms_label(until_ms)),
    );
    KeepAck::Kept { until_ms }
}

/// Releases a departing conn's session ref (the auto-unref half of
/// `MuxSessionRef`): the caller invokes this exactly once per dropped conn.
fn drop_ipc_conn(conn: &IpcConn, state: &mut MuxState, now: u64) {
    // posh#211: a client that gives up on an open (its 15 s first-frame
    // timeout) drops the conn while the session is still unconfirmed — the
    // remote never answered a single OPEN.
    if let Some(s) = conn.session.as_ref().filter(|s| !s.confirmed) {
        util::log_write(
            "warn",
            &format!(
                "session dropped by the client before the remote answered: chan={} after {} OPEN send(s)",
                s.chan.ordinal(),
                s.open_sends
            ),
        );
    }
    if conn.holds_ref {
        state.unref(now);
        log_ref_change("-conn-drop", conn.peer_pid, state);
    }
    if conn.holds_forwards {
        state.unhold(now);
        log_ref_change("-forward-hold", conn.peer_pid, state);
    }
}

// ---------------------------------------------------------------------------
// Wire liveness (posh#162): the probe-based death verdict and its triggers.
// The 2026-08-20 incident proved socket errors cannot be the verdict — the
// daemon heartbeated a closed remote port for over an hour without a single
// recv error (posh#163 tracks where those errors go) — so liveness is decided
// by a POSITIVE probe: once the wire is in doubt each heartbeat re-requests
// the RFC 0013 §3 ident, and a live remote's answer (any sealed inbound)
// clears the doubt. Everything here is pure and clock-free — the loop feeds
// `now`/`last_heard`, the tests feed literals.

/// Silence that puts the wire in doubt and starts the probe. Mirrors the
/// remote's agent fast-fail window
/// ([`AGENT_PEER_ACTIVE`](crate::remote::agent::AGENT_PEER_ACTIVE)): by the
/// time we probe, a live-but-unheard-from remote has already begun
/// fast-failing agent opens toward us.
const PROBE_SILENCE_MS: u64 = 15_000;

/// How long an unanswered probe rides before the dead verdict — a few
/// heartbeat round trips past the first request.
const PROBE_TIMEOUT_MS: u64 = 10_000;

/// The wall-vs-monotonic gap that reads as a suspend (the monotonic clock
/// freezes across one). Anything past a couple of missed heartbeats cannot
/// be scheduler jitter.
const SUSPEND_GAP_MIN_MS: u64 = 2 * HEARTBEAT_INTERVAL;

/// The posh#162 probe state machine. Fresh state is "no doubt"; the
/// thresholds are fields so [`mux_loop`] tests can compress them
/// ([`with_thresholds`](Self::with_thresholds)) while production takes the
/// constants via `Default`.
#[derive(Debug)]
struct WireLiveness {
    silence_ms: u64,
    timeout_ms: u64,
    /// When the current probe episode began (the first in-doubt heartbeat).
    probe_started: Option<u64>,
}

impl Default for WireLiveness {
    fn default() -> Self {
        Self::with_thresholds(PROBE_SILENCE_MS, PROBE_TIMEOUT_MS)
    }
}

impl WireLiveness {
    fn with_thresholds(silence_ms: u64, timeout_ms: u64) -> Self {
        WireLiveness {
            silence_ms,
            timeout_ms,
            probe_started: None,
        }
    }

    /// Sealed inbound arrived: the doubt (and any running probe) clears.
    fn heard(&mut self) {
        self.probe_started = None;
    }

    /// Whether THIS heartbeat should carry the ident request: true from the
    /// moment the wire is in doubt (silence crossing the threshold, or an
    /// explicit [`doubt`](Self::doubt)) until the doubt clears or the
    /// verdict lands. Arms the probe deadline on the first true.
    fn probe_due(&mut self, now: u64, last_heard: u64) -> bool {
        if self.probe_started.is_some() {
            return true;
        }
        if now.saturating_sub(last_heard) < self.silence_ms {
            return false;
        }
        self.probe_started = Some(now);
        true
    }

    /// Put the wire in doubt NOW (a resume gap short of the remote's peer
    /// timeout): heartbeats probe immediately instead of waiting out the
    /// silence threshold. Idempotent on an already-armed probe.
    fn doubt(&mut self, now: u64) {
        self.probe_started.get_or_insert(now);
    }

    /// The death verdict: a probe has run unanswered past its deadline.
    fn dead(&self, now: u64) -> bool {
        self.probe_started
            .is_some_and(|t| now.saturating_sub(t) >= self.timeout_ms)
    }

    /// Force the verdict NOW (the resume fast path: a suspend gap past the
    /// remote's peer timeout proves the endpoint already exited) — backdates
    /// the probe so [`dead`](Self::dead) reports true immediately.
    fn condemn(&mut self, now: u64) {
        self.probe_started = Some(now.saturating_sub(self.timeout_ms));
    }
}

/// The resume detector (posh#162 incident, Finding 2): `now_ms` is
/// `Instant`-based (CLOCK_MONOTONIC) and freezes across suspend, so a
/// wall-clock delta far beyond the monotonic delta between two loop
/// iterations means the host slept in between. Returns the invisible gap
/// once it crosses [`SUSPEND_GAP_MIN_MS`].
fn suspend_gap(wall_delta_ms: u64, mono_delta_ms: u64) -> Option<u64> {
    let gap = wall_delta_ms.saturating_sub(mono_delta_ms);
    (gap >= SUSPEND_GAP_MIN_MS).then_some(gap)
}

/// An in-flight reconnect (posh#162): the wire died; establish attempts
/// ride [`reconnect_backoff_ms`] while the IPC surface keeps serving.
struct Reconnect {
    attempt: u32,
    next_try: u64,
}

/// Reconnect backoff (attempt 0 = the immediate first try). Ramps quickly
/// while an ssh blip may clear, then caps at a minute so a long outage keeps
/// retrying at a polite cadence for as long as refs are held (refs hitting
/// zero mid-reconnect hands over to the normal linger/exit).
fn reconnect_backoff_ms(attempt: u32) -> u64 {
    match attempt {
        0 => 0,
        1 => 2_000,
        2 => 5_000,
        3 => 15_000,
        _ => 60_000,
    }
}

// ---------------------------------------------------------------------------
// The daemon (M1 Task 3, design doc "Lifecycle"): a double-forked,
// process-grouped grandchild per destination key — the session-daemon
// pattern — owning the ssh bootstrap for `posh-server agent` and the client
// half of the agent channels.

/// What ensuring the endpoint for a key produced, for the spawner (Task 4).
#[derive(Debug, PartialEq, Eq)]
pub enum MuxSpawn {
    /// This process bound the socket and forked the daemon; connect now.
    Spawned,
    /// A live daemon already owns the socket (we lost the bind race, or one
    /// was simply already up): connect to it instead.
    AlreadyRunning,
}

enum MuxBind {
    Bound(UnixListener),
    ExistingDaemon,
}

/// The bind seam, unit-testable with two binds in one process: bind wins;
/// on `AddrInUse`, a successful probe connect means a live winner exists
/// (losing race ⇒ defer to it), a dead socket (crash leftover) is unlinked
/// and rebound — the session-daemon stale-socket pattern (github #15: only a
/// genuinely dead socket is reclaimed; a live-but-slow daemon is not).
fn bind_or_probe(path: &Path) -> Result<MuxBind> {
    match UnixListener::bind(path) {
        Ok(l) => return Ok(MuxBind::Bound(l)),
        // "a node is already at this path — probe it." Linux reports EADDRINUSE
        // (AddrInUse); macOS reports EEXIST (AlreadyExists) when a concurrent
        // bind to the same path just won the race — the cold-start loser. Both
        // must route into the live-daemon-defer / dead-socket-reclaim logic
        // below, not the hard-error arm.
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::AddrInUse | std::io::ErrorKind::AlreadyExists
            ) => {}
        Err(e) => return Err(util::Error::Msg(format!("bind {}: {e}", path.display()))),
    }
    if socket_becomes_live(path) {
        return Ok(MuxBind::ExistingDaemon);
    }
    util::log_write(
        "warn",
        &format!("stale mux socket found, cleaning up {}", path.display()),
    );
    let _ = std::fs::remove_file(path);
    UnixListener::bind(path)
        .map(MuxBind::Bound)
        .map_err(|e| util::Error::Msg(format!("bind {}: {e}", path.display())))
}

/// Bounded liveness probe for a contended socket path. Returns `true` as soon
/// as a connect succeeds (a live winner — reclaim would clobber it), and
/// `false` only after the socket stays unconnectable across every attempt (a
/// genuine crash leftover — safe to reclaim). The retry closes the concurrent
/// cold-start window where a winner has bound but the loser probed a beat too
/// early. See [`PROBE_ATTEMPTS`].
fn socket_becomes_live(path: &Path) -> bool {
    for i in 0..PROBE_ATTEMPTS {
        if !crate::session::socket_is_dead(path) {
            return true;
        }
        if i + 1 < PROBE_ATTEMPTS {
            std::thread::sleep(PROBE_RETRY_DELAY);
        }
    }
    false
}

/// Bound on the mux daemon's bootstrap ssh TCP connect. The daemon is
/// SHARED per destination, so a hung ssh here would gate every invocation
/// behind it for the hang's duration (pre-M1 a hang cost only its own
/// invocation); on the resulting bootstrap error the daemon exits and
/// unlinks its socket, so the next invocation's bind reclaims the key.
/// 60 s (posh#290; 10 s before): on a very lossy link ssh's TCP connect and
/// banner exchange alone outlast 10 s, and a killed bootstrap used to be
/// followed by a second ssh from zero. The cost: a hung destination holds
/// invocations to that host up to 60 s.
const MUX_BOOTSTRAP_CONNECT_TIMEOUT_DEFAULT_SECS: u32 = 60;

/// `POSH_MUX_CONNECT_TMOUT` in seconds: the bootstrap ssh's ConnectTimeout.
/// Unset or unparsable is the default; `0` passes no ConnectTimeout at all
/// (ssh's own, which can be the system's TCP timeout).
fn mux_connect_timeout_secs_from(value: Option<&str>) -> Option<u32> {
    match value.and_then(|v| v.trim().parse::<u32>().ok()) {
        Some(0) => None,
        Some(secs) => Some(secs),
        None => Some(MUX_BOOTSTRAP_CONNECT_TIMEOUT_DEFAULT_SECS),
    }
}

/// The mux daemon's bootstrap [`SshOptions`](crate::remote::sshwrap::SshOptions):
/// no posh `-A` (the agent verb IS forwarding) and an explicit real-ssh `-a`
/// (posh#161 — no sshd-forwarded competitor in the remote endpoint's env;
/// see `SshOptions::agent_export`), channels on (RFC 0011 §5 agent channels
/// exist only enveloped), and the bounded ssh ConnectTimeout — factored from
/// [`run_daemon`] so the call shape is pinned by test.
fn mux_ssh_options(
    family: Family,
    port_range: Option<String>,
) -> crate::remote::sshwrap::SshOptions {
    crate::remote::sshwrap::SshOptions {
        family,
        port_range,
        agent_source: None, // the agent verb IS forwarding; no -A
        real_ssh_agent_forward: Some(false), // -a: no sshd-forwarded competitor
        channels: true, // RFC 0011 §6: selected on the bootstrap invocation
        connect_timeout_secs: mux_connect_timeout_secs_from(
            std::env::var("POSH_MUX_CONNECT_TMOUT").ok().as_deref(),
        ),
        control_path: None, // a reconnect never rides a possibly-stale master
        agent_export: false, // no session here to export into
    }
}

/// The COLD SEED's bootstrap options: [`mux_ssh_options`] plus the
/// `POSH_SSH_SHARE` control path, so the foreground endpoint bootstrap after
/// a `ph host:` choice rides the ssh master the picker's list probe left
/// (one fresh login instead of two). Only the seed shares: a detached
/// daemon's (re)establish keeps [`mux_ssh_options`] and its own fresh
/// connection, because a reconnect usually follows a network change that
/// may have stranded any master.
fn seed_ssh_options(
    family: Family,
    port_range: Option<String>,
    control_path: Option<PathBuf>,
) -> crate::remote::sshwrap::SshOptions {
    crate::remote::sshwrap::SshOptions {
        control_path,
        ..mux_ssh_options(family, port_range)
    }
}

/// Ensure the mux daemon for `key` toward ssh destination `dest`
/// (`[user@]host`, what [`sshwrap::run`](crate::remote::sshwrap::run) takes).
/// Binds `mux/<key>.sock` (losing a race defers to the live winner; a stale
/// socket is reclaimed), double-forks like a session daemon, and in the
/// grandchild drives the ssh bootstrap for `posh-server agent --client-id
/// <id>` (channels implied — RFC 0011 §5 agent channels exist only enveloped)
/// before entering [`mux_loop`]. `agent_source` is the FDR 0004-resolved
/// local agent socket the spawning invocation carries (design doc
/// "Security": the endpoint inherits the spawner's resolved source).
///
/// The daemon's wire-establish sequence (the posh#162 reconnect seam): the
/// ssh bootstrap for `posh-server agent --client-id <id>` → address resolve
/// → key decode → connected UDP socket. Factored from [`run_daemon`] so
/// [`mux_loop`] can re-run it after a dead-wire verdict; tests inject their
/// own closure (an in-process fake peer) at the same seam. Each attempt is
/// bounded by the ssh ConnectTimeout ([`mux_connect_timeout_secs_from`]).
fn establish_wire(dest: &str, family: Family, port_range: Option<String>) -> Result<Connection> {
    let tail = agent_tail(dest, family, port_range.as_deref());
    let opts = mux_ssh_options(family, port_range);
    // Detached (no tty), so never the modal-hosted driver: a prompt here
    // cannot be answered. The cold first connect under a live takeover runs
    // this same bootstrap in the foreground modal instead and seeds the
    // daemon ([`seed_cold_endpoint`], posh#198); a reconnect has trust
    // already and runs here.
    let (host, port, key_b64) =
        crate::remote::sshwrap::bootstrap(dest, &tail, &opts, None)?;
    wire_from_report(&host, port, &key_b64, family)
}

/// The endpoint's bootstrap tail: `posh-server agent --client-id <id>`, the
/// id made per endpoint ([`endpoint_client_id`]).
fn agent_tail(dest: &str, family: Family, port_range: Option<&str>) -> Vec<String> {
    let key = endpoint_key(dest, family, port_range);
    let id = match mux_dir() {
        Ok(dir) => endpoint_client_id(&client_id(), &dir, &key),
        Err(_) => client_id(),
    };
    vec!["agent".to_string(), "--client-id".to_string(), id]
}

/// The client id one local endpoint gives its remote half (posh#290): the
/// host's [`client_id`] plus a short hash of the endpoint's socket dir, its
/// destination key and this build's protocol stamp. Two endpoints on one
/// client host (another build, another `POSH_DIR`, `-4`) then never claim
/// the same remote name and stop each other's half; one endpoint keeps the
/// same id across its reconnects, so its newer half takes the name over
/// from its older one. An older remote accepts the id as it is (`.` is in
/// the id charset).
fn endpoint_client_id(base: &str, mux_dir: &Path, key: &str) -> String {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = FNV_OFFSET;
    let parts: [&[u8]; 3] = [
        mux_dir.as_os_str().as_encoded_bytes(),
        key.as_bytes(),
        MUX_PROTO_STAMP.as_bytes(),
    ];
    for part in parts {
        for byte in part.iter().chain(std::iter::once(&0u8)) {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(FNV_PRIME);
        }
    }
    format!("{base}.{:08x}", hash >> 32)
}

/// The tail of a wire establish: the bootstrap's `(host, port, key)` report →
/// address resolve → key decode → connected UDP socket.
fn wire_from_report(host: &str, port: u16, key_b64: &str, family: Family) -> Result<Connection> {
    let addr = crate::remote::client::resolve(host, port, family)?;
    let udp_key = crate::remote::crypto::Key::from_base64(key_b64.trim())?;
    Connection::client(addr, &udp_key)
}

/// A bootstrap the foreground attach already ran for the endpoint (FDR 0019
/// Phase 2, posh#198): the remote `posh-server agent` is up and waiting for
/// its first datagram, and the daemon's FIRST establish uses this report
/// instead of bootstrapping itself. The key rides in memory across the
/// double fork, never on argv or the environment.
pub struct SeededEndpoint {
    host: String,
    port: u16,
    key: String,
}

/// The cold first connect under a live terminal takeover (posh#198): when
/// the endpoint socket for `dest` is not connectable, run the endpoint's
/// bootstrap ssh in the takeover's interactive modal — so a first-connect
/// host-key / password / 2FA prompt is answered ONCE, there — and return the
/// report for [`ensure_mux`] to seed the daemon with. `None` when the socket
/// is connectable (a warm endpoint: no ssh runs, nothing changes). A
/// bootstrap failure is the ensure's failure, so the front door's fallback
/// applies exactly as to a detached bootstrap that failed.
pub fn seed_cold_endpoint(
    dest: &str,
    family: Family,
    port_range: Option<&str>,
    takeover: &mut crate::remote::connect_progress::Takeover,
) -> Result<Option<SeededEndpoint>> {
    let key = endpoint_key(dest, family, port_range);
    if UnixStream::connect(mux_socket_path(&key)?).is_ok() {
        return Ok(None);
    }
    let opts = seed_ssh_options(
        family,
        port_range.map(str::to_string),
        crate::remote::sshwrap::shared_control_path(),
    );
    let (host, port, key) =
        crate::remote::sshwrap::bootstrap(dest, &agent_tail(dest, family, port_range), &opts, Some(takeover))?;
    // The ssh phase retired the progress modal; the spawn + hello that follow
    // run behind a fresh one.
    takeover.ensure_modal();
    Ok(Some(SeededEndpoint { host, port, key }))
}

/// What an endpoint is ensured FOR: the per-invocation facts a daemon
/// inherits from its spawner. [`ensure_mux`] takes one and hands it to
/// [`run_daemon`] when it spawns, so the destination, the address shape and
/// the inherited agent source travel together instead of as a positional
/// run of five.
pub struct EndpointRequest {
    /// The ssh destination (`[user@]host`) — what
    /// [`sshwrap::run`](crate::remote::sshwrap::run) takes, and what
    /// [`dest_key`] slugs.
    pub dest: String,
    pub family: Family,
    pub port_range: Option<String>,
    /// The spawner's FDR 0004-resolved local agent socket, inherited by a
    /// daemon this request spawns (design doc "Security"). `None` asks for a
    /// SESSION-ONLY endpoint: a forwarding-off attach still wants the M2
    /// session channel, and the endpoint it gets forwards no agent and
    /// answers every agent OPEN with FAIL.
    pub agent_source: Option<PathBuf>,
    /// posh#198: a bootstrap the foreground attach already ran, consumed by
    /// the first daemon this request spawns.
    pub seed: Option<SeededEndpoint>,
}

/// Returns in the SPAWNER only; the daemon grandchild exits the process.
pub fn run_daemon(key: &str, req: EndpointRequest) -> Result<MuxSpawn> {
    let EndpointRequest {
        dest,
        family,
        port_range,
        agent_source,
        seed,
    } = req;
    let sock = mux_socket_path(key)?;
    let listener = match bind_or_probe(&sock)? {
        MuxBind::ExistingDaemon => return Ok(MuxSpawn::AlreadyRunning),
        MuxBind::Bound(l) => l,
    };
    // FDR 0016: record the destination beside the socket so the session
    // picker can enumerate the connected hosts (`live_endpoint_dests`) — the
    // slug key is not reversible. Best-effort: a missing file only drops the
    // host from the all-hosts picker.
    let _ = std::fs::write(dest_sidecar(&sock), &dest);
    if util::double_fork()? {
        drop(listener);
        // Give the grandchild a beat to exist before the spawner connects
        // (the socket is already bound, so a fast connect just queues).
        std::thread::sleep(std::time::Duration::from_millis(10));
        return Ok(MuxSpawn::Spawned);
    }

    // The daemon grandchild. Mirror daemon_main: detach stdio, log to a
    // per-key file beside the socket, record panics, name terminating
    // signals. Drop the spawner's other descriptors first (FDR 0019): the
    // foreground attach holds its terminal takeover — the establish modal's
    // PTY and ndjson pipe, the stderr capture — across this spawn, and a
    // daemon pinning that pipe would keep the modal's renderer from ever
    // seeing EOF (a SIGKILL-after-grace stall on every first frame).
    util::shed_creator(&[listener.as_raw_fd()]);
    util::redirect_stdio_devnull();
    let _ = util::log_init(&sock.with_extension("log"));
    std::panic::set_hook(Box::new(|info| {
        util::log_write("error", &format!("mux daemon panic: {info}"));
    }));
    util::install_daemon_signal_handlers();
    // SIGUSR2 appends a one-line status to the daemon's log (FDR 0007's dump
    // surface, mux shape). Also load-bearing as a handler: without it the
    // default disposition would TERMINATE the daemon — and with it every
    // session's agent forwarding to this destination (posh#161 blast radius).
    util::install_sigusr2_handler();

    let result = (|| -> Result<()> {
        // posh#198: a seeded first establish connects to the remote the
        // foreground modal already bootstrapped; reconnects bootstrap here.
        let conn = match seed {
            Some(s) => wire_from_report(&s.host, s.port, &s.key, family)?,
            None => establish_wire(&dest, family, port_range.clone())?,
        };
        let peer = conn
            .remote()
            .map_or_else(|| "unknown".to_string(), |a| a.to_string());
        util::log_write(
            "info",
            &format!("mux daemon started key={key} dest={dest} peer={peer}"),
        );
        let mut reestablish = || establish_wire(&dest, family, port_range.clone());
        mux_loop(
            listener,
            conn,
            agent_source.as_deref(),
            linger_ms_from_env(),
            key,
            &mut reestablish,
            WireLiveness::default(),
        );
        Ok(())
    })();
    let _ = std::fs::remove_file(&sock);
    match result {
        Ok(()) => {
            util::log_write("info", &format!("mux daemon exiting key={key}"));
            std::process::exit(0);
        }
        Err(e) => {
            util::log_write("error", &format!("mux daemon failed key={key}: {e}"));
            std::process::exit(1);
        }
    }
}

/// The `ClientMessage` heartbeat body: the connection keepalive is the SAME
/// mechanism the roaming client uses — a session-channel instruction at
/// least every [`HEARTBEAT_INTERVAL`] (`drive_client`'s `session_due` arm) —
/// not a new wire message. The agent-only remote discards session-kind
/// instructions but counts them as authentic peer activity (they cleared the
/// AEAD seal), which is exactly what keeps its `last_heard`/election marker
/// fresh. Zero rows/cols and an empty input stream: there is no session.
/// While no remote ident is held, the caps carry the RFC 0013 §3 identity
/// request (the remote answers with one Empty frame; the request stops the
/// moment the answer lands). Every heartbeat also carries the client's agent
/// service state (RFC 0011 §5.1, posh#273), so the host can say why its
/// agent requests fail.
fn heartbeat_message(request_ident: bool, service: caps::AgentService) -> Vec<u8> {
    let mut entries = Vec::new();
    if request_ident {
        // RFC 0017 §7: the forwarding question rides wherever the ident
        // request does, so the one answering frame settles both.
        entries.push(caps::Cap {
            id: caps::CAP_SERVER_IDENT,
            payload: vec![],
        });
        entries.push(caps::Cap {
            id: caps::CAP_TCP_FORWARD,
            payload: vec![],
        });
    }
    entries.push(service.cap());
    sync::ClientMessage {
        flags: 0,
        caps: entries,
        acked_frame: 0,
        rows: 0,
        cols: 0,
        input_base: 0,
        input: Vec::new(),
    }
    .encode()
}

/// The daemon's event loop — `drive_client` minus everything session, plus
/// the IPC listener: polls the IPC socket + per-conn fds, the enveloped UDP
/// connection, and the local-agent proxy's channel fds. Server-initiated
/// agent OPENs dial the local `agent_source` while a session ref is held;
/// with `refs == 0` every OPEN is answered FAIL and open channels are closed
/// on the unref-to-zero edge (the FDR 0014 M1 policy, client-enforced). An
/// `agent_source` of `None` is a SESSION-ONLY endpoint: no local proxy is
/// built at all, and every OPEN takes that same FAIL path for the whole
/// life of the daemon rather than a second refusal of its own.
/// Outbound traffic drains through `iteration_sends(None, ..)` with RTO
/// pacing; a heartbeat session instruction rides at least every
/// [`HEARTBEAT_INTERVAL`]. Exits on the linger expiry or a terminating
/// signal; the remote side's Drop follows from the ensuing silence (its
/// peer timeout). Factored from [`run_daemon`] so tests drive it in-process
/// over loopback UDP against a real Task 2 `agent_only_loop` peer.
///
/// Closes every live proxied channel, or nothing at all on a session-only
/// endpoint. The unref-to-zero sweep runs on every endpoint, so it reads
/// better as one helper than as an `if let` at each of its five edges.
fn close_agent_channels(proxy: &mut Option<AgentClient>) -> Vec<AgentRecord> {
    proxy.as_mut().map_or_else(Vec::new, AgentClient::close_all)
}

fn mux_loop(
    listener: UnixListener,
    mut conn: Connection,
    agent_source: Option<&Path>,
    linger_ms: u64,
    key: &str,
    reestablish: &mut dyn FnMut() -> Result<Connection>,
    mut liveness: WireLiveness,
) {
    let _ = listener.set_nonblocking(true);
    let mut fragmenter = sync::Fragmenter::new();
    let mut assembly = sync::FragmentAssembly::new();
    let mut agent_mux = AgentChannelMux::new_client();
    let mut proxy = agent_source.map(|s| AgentClient::new(s.to_path_buf()));
    // FDR 0023 / RFC 0017: the `-L` listeners this daemon owns for its
    // invocations, the forward stream engine, and the accepted TCP sockets.
    // The listeners outlive a wire reconnect; the engine and the sockets do
    // not (RFC 0017 §8). `remote_forward` is what the far end said about
    // serving the kind — `None` until its ident frame arrives, and again
    // after a dead-wire verdict; nothing is accepted while it is not
    // `Some(true)`, so connections wait in the listen queue meanwhile.
    let mut fwd_mux = forward::ForwardMux::new_client();
    let mut fwd_pump = forward::ForwardPump::new();
    let mut listeners: Vec<forward::ForwardListener> = Vec::new();
    let mut remote_forward: Option<bool> = None;
    let mut notices: Vec<forward::ForwardNotice> = Vec::new();
    let mut accept_pause_until: u64 = 0;
    // `(conn_id, deadline)`: forward requests whose listeners are bound but
    // whose ack waits for the far end's answer (`remote_forward`).
    let mut pending_forward_acks: Vec<(u64, u64)> = Vec::new();
    let mut state = MuxState::new(linger_ms, now_ms());
    let mut conns: Vec<IpcConn> = Vec::new();
    // M2 session channels: the wire allocator (ordinal 1 = SESSION_CHANNEL,
    // reserved for the bare heartbeat stream — session channels start at 2),
    // the ChannelId → conn_id routing table (conn ids are stable across Vec
    // index shifts), and closes owed to the wire after their conn is gone.
    let mut alloc = channel::ChannelAllocator::new(channel::Role::Client);
    let reserved = alloc.next(channel::KIND_SESSION);
    debug_assert_eq!(reserved, channel::SESSION_CHANNEL);
    let mut routes: std::collections::HashMap<channel::ChannelId, u64> =
        std::collections::HashMap::new();
    let mut pending_closes: Vec<PendingClose> = Vec::new();
    let mut next_conn_id: u64 = 1;
    let mut verbs: Vec<MuxSessionVerb> = Vec::new();
    let eager_open = eager_open_from(std::env::var("POSH_MUX_EAGER_OPEN").ok().as_deref());
    let fast_establish = crate::remote::client::fast_establish_from(
        std::env::var("POSH_FAST_ESTABLISH").ok().as_deref(),
    );
    // `None` = never sent, so the FIRST heartbeat goes on the first
    // iteration — the remote learns its peer address within ms of the
    // connection coming up. (A `0` sentinel would NOT work: `now_ms()` is
    // monotonic from a recent base, not epoch ms, so early in the daemon
    // process `now - 0` sits below HEARTBEAT_INTERVAL and the first
    // heartbeat would wait until the clock crossed 3 s — the same trap
    // relay.rs's `wait_for_handshake` documents.)
    let mut last_send: Option<u64> = None;
    // posh#273: the agent service state last logged and sent (None = never).
    let mut last_service: Option<caps::AgentService> = None;
    let mut last_heard: u64 = now_ms();
    // posh#161 observability: wire recv errors, edge-logged once per episode.
    // On a connected UDP socket an exited remote endpoint surfaces here as
    // ECONNREFUSED (ICMP port unreachable) — the one client-side signal that
    // distinguishes "remote died" from a merely idle connection (an idle M1
    // remote legitimately sends nothing, so heard-age alone proves nothing).
    let mut recv_err_logged = false;
    // RFC 0013 §3: the remote endpoint's identity — requested on every
    // heartbeat until held, then reported on the status line (`mux ls`'s
    // remote= column, the "what build is the far end" answer). Cleared on a
    // dead-wire verdict (posh#162: a held ident must not outlive its wire).
    let mut remote_ident: Option<caps::ServerIdent> = None;
    // posh#162 wire liveness companions to the injected probe machine: the
    // truthful connection state, the wall-vs-monotonic resume detector's
    // previous readings, and the in-flight reconnect (None = wire trusted).
    let mut conn_state = MuxConnState::Connected;
    let mut reconnect: Option<Reconnect> = None;
    let mut wall_prev = std::time::SystemTime::now();
    let mut mono_prev = now_ms();

    loop {
        if util::take_flag(&util::SIGTERM_RECEIVED) {
            let signo = util::LAST_SIGNAL.load(std::sync::atomic::Ordering::Acquire);
            util::log_write(
                "info",
                &format!("{} received, mux daemon winding down", util::signal_name(signo)),
            );
            break;
        }
        let now = now_ms();

        // posh#162 resume detection: `now_ms` is CLOCK_MONOTONIC and freezes
        // across suspend, so wall time racing ahead of it means the host
        // slept. Past the remote's peer timeout the endpoint has PROVABLY
        // exited (its clock kept running while ours froze) — condemn the
        // wire and reconnect without waiting out a probe; a shorter gap only
        // puts the wire in doubt (the remote may have survived it).
        let wall_now = std::time::SystemTime::now();
        let wall_delta = wall_now
            .duration_since(wall_prev)
            .map_or(0, |d| d.as_millis() as u64);
        let mono_delta = now.saturating_sub(mono_prev);
        wall_prev = wall_now;
        mono_prev = now;
        if reconnect.is_none() {
            if let Some(gap) = suspend_gap(wall_delta, mono_delta) {
                if gap >= crate::remote::server::PEER_TIMEOUT {
                    util::log_write(
                        "info",
                        &format!("resume gap {gap}ms >= remote peer timeout: wire condemned"),
                    );
                    liveness.condemn(now);
                } else {
                    util::log_write("info", &format!("resume gap {gap}ms: probing the wire"));
                    liveness.doubt(now);
                }
            }
        }

        // Wake for the next heartbeat, the linger expiry, the agent mux's
        // fresh sends / RTO retransmissions (RFC 0011 §5), and the M2
        // session-channel open/close retransmit cadence.
        let mut deadline = last_send.map_or(now, |t| t.saturating_add(HEARTBEAT_INTERVAL));
        if let Some(d) = state.next_deadline() {
            deadline = deadline.min(d);
        }
        if let Some(d) = agent_mux.next_deadline(conn.rto()) {
            deadline = deadline.min(d.max(now));
        }
        if reconnect.is_none() {
            if let Some(d) = fwd_mux.next_deadline(conn.rto()) {
                deadline = deadline.min(d.max(now));
            }
        }
        for c in &conns {
            if let Some(s) = &c.session {
                if !s.confirmed {
                    let due = s.last_open_send.map_or(now, |t| {
                        t + open_resend_interval(s.open_sends, conn.rto(), fast_establish)
                    });
                    deadline = deadline.min(due.max(now));
                }
            }
        }
        for p in &pending_closes {
            let due = p.last_send.map_or(now, |t| t + conn.rto());
            deadline = deadline.min(due.max(now));
        }
        let timeout = deadline.saturating_sub(now).min(1000) as i32;

        let mut fds = vec![
            util::pollfd(listener.as_raw_fd(), libc::POLLIN),
            util::pollfd(conn.raw_fd(), libc::POLLIN),
        ];
        // IPC conns occupy 2..2+n_ipc; accepts below push AFTER them, so this
        // iteration's fd<->conn index mapping stays stable (daemon.rs pattern).
        let n_ipc = conns.len();
        for c in &conns {
            fds.push(util::pollfd(c.stream.as_raw_fd(), libc::POLLIN));
        }
        let agent_base = fds.len();
        if let Some(p) = proxy.as_ref() {
            fds.extend_from_slice(&p.pollfds());
        }
        // Forwarding listeners, then the forwarded sockets. The listeners
        // are polled only while a wire that serves `forward` channels is up:
        // otherwise a connection waits in the kernel's listen queue, which a
        // browser rides out, instead of being accepted and dropped.
        let listen_base = fds.len();
        let accepting =
            reconnect.is_none() && remote_forward == Some(true) && now >= accept_pause_until;
        if accepting {
            for l in &listeners {
                fds.push(util::pollfd(l.listener.as_raw_fd(), libc::POLLIN));
            }
        }
        let pump_base = fds.len();
        fds.extend_from_slice(&fwd_pump.pollfds(&fwd_mux));

        match util::poll(&mut fds, timeout) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                util::log_write("error", &format!("mux poll failed: {e}"));
                break;
            }
        }
        let now = now_ms();

        // New IPC connections.
        if fds[0].revents & libc::POLLIN != 0 {
            while let Ok((stream, _)) = listener.accept() {
                let _ = stream.set_nonblocking(true);
                conns.push(IpcConn::with_id(stream, next_conn_id));
                next_conn_id += 1;
            }
        }

        // Enveloped datagrams: agent-kind instructions dispatch through the
        // channel mux; session-kind carries nothing here (the daemon IS the
        // client — the remote sends no session frames) but any admitted
        // instruction is authentic peer activity.
        if fds[1].revents & libc::POLLIN != 0 {
            loop {
                match conn.recv() {
                    Ok(Some(payload)) => {
                        let Ok(frag) = sync::Fragment::from_bytes(&payload) else {
                            continue;
                        };
                        let Some(assembled) = assembly.add(frag) else {
                            continue;
                        };
                        let Some((chan, message)) = channel::open_mux_instruction(&assembled)
                        else {
                            util::log_write(
                                "warn",
                                "mux: discarded instruction: bad envelope or foreign channel",
                            );
                            continue;
                        };
                        last_heard = now_ms();
                        liveness.heard();
                        if recv_err_logged {
                            recv_err_logged = false;
                            util::log_write("info", "mux wire recv recovered");
                        }
                        if chan.kind() == channel::KIND_FORWARD {
                            // A straggler from a wire already condemned: the
                            // engine was rebuilt for the NEXT wire, whose
                            // channel ordinals restart at 1, so letting this
                            // in would tombstone identifiers the new wire is
                            // about to use.
                            if reconnect.is_some() {
                                continue;
                            }
                            // RFC 0017: the far end's half of a forwarded
                            // TCP connection. A FAIL (the target refused)
                            // ends that one connection and becomes a notice
                            // for the invocation that owns the forward.
                            let events =
                                fwd_mux.on_instruction(chan, message, now_ms(), conn.rto());
                            notices.extend(fwd_pump.on_events(&events));
                            continue;
                        }
                        if chan.kind() != channel::KIND_AGENT {
                            // RFC 0013 §3: the remote answers our heartbeat
                            // ident request with an Empty frame on the
                            // reserved channel (which otherwise carries
                            // nothing daemon-ward).
                            if chan == channel::SESSION_CHANNEL && remote_ident.is_none() {
                                if let Ok(f) = sync::ServerFrame::decode(message) {
                                    if let Some(cap) =
                                        caps::find(&f.caps, caps::CAP_SERVER_IDENT)
                                    {
                                        if let Ok(id) = caps::decode_server_ident(&cap.payload)
                                        {
                                            // RFC 0017 §7: the frame that
                                            // carries the identity also
                                            // says whether the far end
                                            // serves `forward` channels.
                                            let serves = caps::find(
                                                &f.caps,
                                                caps::CAP_TCP_FORWARD,
                                            )
                                            .is_some_and(|c| {
                                                c.payload.first()
                                                    == Some(&caps::TCP_FORWARD_VERSION)
                                            });
                                            util::log_write(
                                                "info",
                                                &format!(
                                                    "remote endpoint: posh {} tcp_forward={}",
                                                    id.build(),
                                                    if serves { "yes" } else { "no" }
                                                ),
                                            );
                                            remote_forward = Some(serves);
                                            remote_ident = Some(id);
                                        }
                                    }
                                }
                            }
                            // M2 session channels (ordinal >= 2, the wire
                            // micro-envelope); ordinal 1 stays the bare
                            // heartbeat stream and is ignored as before.
                            if chan.kind() == channel::KIND_SESSION
                                && chan != channel::SESSION_CHANNEL
                            {
                                let srtt = conn.srtt() as u32;
                                let Some(owner) = routes.get(&chan).copied() else {
                                    continue; // straggler on a closed channel
                                };
                                let Some(ci) =
                                    conns.iter_mut().find(|c| c.conn_id == owner)
                                else {
                                    continue;
                                };
                                let Some(sess) = ci.session.as_mut() else {
                                    continue;
                                };
                                // Any inbound on the identifier proves our
                                // OPEN arrived (§3.3): flush what queued.
                                if !sess.confirmed {
                                    sess.confirmed = true;
                                    let chan = sess.chan;
                                    util::log_write(
                                        "info",
                                        &format!(
                                            "session confirmed by the remote: chan={} after {} OPEN send(s), first reply kind={:?}",
                                            chan.ordinal(),
                                            sess.open_sends,
                                            message.first()
                                        ),
                                    );
                                    for m in std::mem::take(&mut sess.queued) {
                                        send_session_wire(
                                            &mut conn,
                                            &mut fragmenter,
                                            chan,
                                            SESSION_WIRE_DATA,
                                            &m,
                                        );
                                    }
                                }
                                match message.first() {
                                    Some(&SESSION_WIRE_DATA) => {
                                        // Track every durable offset for a later
                                        // reconnect re-drive by peeking the
                                        // relayed frame's acks: the frame ceiling
                                        // (posh#162 frame continuity), the
                                        // daemon-applied input offset, and the
                                        // echo-ack offset. `.max` keeps each
                                        // monotonic — a decode failure or a
                                        // reordered/Empty frame (which carries the
                                        // last acks) just leaves the cursor put.
                                        if let Ok(f) =
                                            sync::ServerFrame::decode(&message[1..])
                                        {
                                            sess.resume.advance_from_frame(
                                                f.frame_num,
                                                f.input_ack,
                                                f.echo_ack,
                                            );
                                        }
                                        let framed =
                                            encode_session_frame(srtt, &message[1..]);
                                        let _ = send_mux_frame(
                                            ci,
                                            MuxTag::SessionFrame,
                                            &framed,
                                        );
                                    }
                                    Some(&SESSION_WIRE_SWITCH) => {
                                        // FDR 0012 §3.1: the remote bridge
                                        // re-homed this channel to a new
                                        // session. TWO things happen, and
                                        // neither replaces the other.
                                        //
                                        // Update the stored target, so a
                                        // later wire reconnect re-drives the
                                        // OPEN with the SWITCHED session and
                                        // not the original (posh#162). The
                                        // client does not re-OPEN — the
                                        // bridge already re-homed and its
                                        // frames are flowing.
                                        sess.target = message[1..].to_vec();
                                        // And forward it, because the CLIENT
                                        // process owns the FDR 0016 viewport
                                        // bookkeeping and cannot see this
                                        // wire. Without the hop a roaming
                                        // viewport's `current` stays frozen
                                        // at whatever it attached to and the
                                        // session it was moved out of is
                                        // never stacked.
                                        let _ = send_mux_frame(
                                            ci,
                                            MuxTag::SessionSwitched,
                                            &message[1..],
                                        );
                                        util::log_write(
                                            "info",
                                            &format!(
                                                "session channel {} retargeted to {}",
                                                chan.ordinal(),
                                                String::from_utf8_lossy(&message[1..])
                                            ),
                                        );
                                    }
                                    Some(&SESSION_WIRE_CLOSE) => {
                                        let close = MuxSessionClose {
                                            remote: true,
                                            payload: message[1..].to_vec(),
                                        };
                                        let _ = send_mux_frame(
                                            ci,
                                            MuxTag::SessionClose,
                                            &close.encode(),
                                        );
                                        ci.session = None;
                                        routes.remove(&chan);
                                        if ci.holds_ref {
                                            ci.holds_ref = false;
                                            let was = state.serviceable();
                                            state.unref(now_ms());
                                            log_ref_change(
                                                "-wire-close",
                                                ci.peer_pid,
                                                &state,
                                            );
                                            if was && !state.serviceable() {
                                                agent_mux.queue_records(
                                                    &close_agent_channels(&mut proxy),
                                                );
                                            }
                                        }
                                    }
                                    // Unknown micro-kind: forward compat.
                                    _ => {}
                                }
                            }
                            continue;
                        }
                        let recs = agent_mux.on_instruction(chan, message);
                        // Agent service needs BOTH a held ref and an agent to
                        // serve; a session-only endpoint fails every OPEN for
                        // its whole life, down this same path.
                        if let Some(p) = proxy.as_mut().filter(|_| state.serviceable()) {
                            let replies = p.apply_records(&recs);
                            agent_mux.queue_records(&replies);
                        } else {
                            // FDR 0014 M1 policy: refs == 0 (or no agent
                            // source at all) ⇒ agent service off — answer
                            // every OPEN with FAIL and hand nothing to the
                            // local agent.
                            let fails: Vec<AgentRecord> = recs
                                .iter()
                                .filter(|r| r.kind == RecordKind::Open)
                                .map(|r| AgentRecord {
                                    channel: r.channel,
                                    kind: RecordKind::Fail,
                                    payload: Vec::new(),
                                })
                                .collect();
                            if !fails.is_empty() {
                                agent_mux.queue_records(&fails);
                            }
                        }
                    }
                    Ok(None) => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) => {
                        if !recv_err_logged {
                            recv_err_logged = true;
                            util::log_write(
                                "warn",
                                &format!("mux wire recv error: {e} (remote endpoint gone?)"),
                            );
                        }
                        break;
                    }
                }
            }
        }

        // Local-agent reply bytes onto the per-channel outboxes (one
        // signalled fd drives the whole sweep, as in the sibling loops).
        if (agent_base..listen_base)
            .any(|i| fds[i].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0)
        {
            if let Some(p) = proxy.as_mut() {
                agent_mux.queue_records(&p.read_channels());
            }
        }

        // Forwards (FDR 0023). A far end that turned out not to serve the
        // kind ends every forward, and says why; otherwise new connections
        // are accepted (each opens a channel) and one pass moves bytes
        // between the accepted sockets and their streams.
        if remote_forward == Some(false) && !listeners.is_empty() {
            let text = forward_unsupported_text(remote_ident.as_ref());
            let mut owners: Vec<u64> = listeners.iter().map(|l| l.owner).collect();
            owners.dedup();
            listeners.clear();
            for owner in owners {
                if let Some(i) = pending_forward_acks.iter().position(|(o, _)| *o == owner) {
                    // Still waiting for its ack: the request simply fails.
                    pending_forward_acks.remove(i);
                    util::log_write("warn", &format!("forward request refused: {text}"));
                    if let Some(c) = conns.iter_mut().find(|c| c.conn_id == owner) {
                        let ack = ForwardAck { ok: false, text: text.clone() };
                        let _ = send_mux_frame(c, MuxTag::ForwardAck, &ack.encode());
                    }
                } else {
                    send_forward_notice(&mut conns, owner, true, &text);
                }
            }
        }
        // Requests bound while the far end had not yet said whether it
        // serves forwarding are acked once it has — or after a bounded
        // wait, so a wire that is down does not hold an invocation up (its
        // connections wait in the listen queue instead).
        pending_forward_acks.retain(|&(owner, deadline)| {
            if remote_forward != Some(true) && now < deadline {
                return true;
            }
            if let Some(c) = conns.iter_mut().find(|c| c.conn_id == owner) {
                let ack = ForwardAck { ok: true, text: String::new() };
                let _ = send_mux_frame(c, MuxTag::ForwardAck, &ack.encode());
            }
            false
        });
        if accepting
            && (listen_base..pump_base).any(|i| fds[i].revents & libc::POLLIN != 0)
            && forward::accept_pending(&listeners, &mut fwd_mux, &mut fwd_pump)
        {
            // An accept that failed leaves its listener readable: stop
            // polling the listeners for a second rather than spin the loop
            // that also carries every session.
            accept_pause_until = now_ms() + 1_000;
        }
        if reconnect.is_none() {
            fwd_pump.service(&mut fwd_mux, &fds[pump_base..]);
        }
        for n in notices.drain(..) {
            send_forward_notice(&mut conns, n.owner, false, &n.text);
        }

        // IPC traffic on the polled prefix; walk backwards so removal is
        // safe. A departing conn auto-unrefs; the unref-to-zero edge closes
        // every open agent channel (the M1 exposure bound — linger keeps the
        // CONNECTION, never agent service).
        let ctx = MuxStatusCtx {
            key,
            conn_state,
            peer: conn.remote(),
            heard_age_ms: now.saturating_sub(last_heard),
            channels: proxy
                .as_ref()
                .map_or(0, AgentClient::live_channel_count),
            agent_source,
            congestion: agent_mux.congestion_summary(),
            remote_ident: remote_ident.as_ref(),
            session_channels: conns.iter().filter(|c| c.session.is_some()).count(),
            forwards: listeners.len(),
            forward_stats: fwd_mux.stats(),
        };
        // The FDR 0007 on-demand dump, mux-daemon shape: the same line
        // `posh mux ls` reports, appended to the daemon's own log. NOTE:
        // heard= grows without bound on a healthy IDLE M1 connection (the
        // remote sends nothing unprompted); the recv-error lines above are
        // the remote-death signal, not this age.
        if util::take_flag(&util::SIGUSR2_RECEIVED) {
            util::log_write("status", &status_line(&ctx, &state));
        }
        let mut i = conns.len().min(n_ipc);
        while i > 0 {
            i -= 1;
            if fds[2 + i].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) == 0 {
                continue;
            }
            verbs.clear();
            if !process_ipc_conn(&mut conns[i], &mut state, &ctx, &mut verbs) {
                let dead = conns.remove(i);
                // A departing conn's open channel owes the wire a close.
                if let Some(s) = dead.session.as_ref() {
                    routes.remove(&s.chan);
                    pending_closes.push(PendingClose {
                        chan: s.chan,
                        payload: Vec::new(),
                        sends: 0,
                        last_send: None,
                    });
                }
                // A departing conn takes its forwards with it: the listeners
                // close and every connection through them is aborted.
                if dead.holds_forwards {
                    listeners.retain(|l| {
                        if l.owner == dead.conn_id {
                            util::log_write(
                                "info",
                                &format!("forward {} closed (its invocation ended)", l.spec.bind_label()),
                            );
                        }
                        l.owner != dead.conn_id
                    });
                    fwd_pump.drop_owner(dead.conn_id, &mut fwd_mux);
                }
                let was_serviceable = state.serviceable();
                drop_ipc_conn(&dead, &mut state, now);
                if was_serviceable && !state.serviceable() {
                    agent_mux.queue_records(&close_agent_channels(&mut proxy));
                }
                continue;
            }
            // Apply the M2 session verbs this conn produced.
            for verb in verbs.drain(..) {
                match verb {
                    MuxSessionVerb::Open(target) => {
                        if let Some(s) = &conns[i].session {
                            // Idempotent re-open: re-ack the same grant so a
                            // retrying client never hangs.
                            let ack = MuxSessionOpenAck::Granted {
                                ordinal: s.chan.ordinal(),
                            };
                            let _ = send_mux_frame(
                                &mut conns[i],
                                MuxTag::SessionOpenAck,
                                &ack.encode(),
                            );
                            continue;
                        }
                        let live = conns.iter().filter(|c| c.session.is_some()).count();
                        if live >= MAX_LOCAL_SESSION_CHANNELS {
                            let ack = MuxSessionOpenAck::Refused {
                                reason: "session channel table full".into(),
                            };
                            let _ = send_mux_frame(
                                &mut conns[i],
                                MuxTag::SessionOpenAck,
                                &ack.encode(),
                            );
                            continue;
                        }
                        let chan = alloc.next(channel::KIND_SESSION);
                        routes.insert(chan, conns[i].conn_id);
                        if !conns[i].holds_ref {
                            conns[i].holds_ref = true;
                            state.add_ref();
                            log_ref_change("+session-open", conns[i].peer_pid, &state);
                        }
                        // posh#211: the local half of the open's timeline —
                        // with the wire-send and confirm lines below, the log
                        // says whether an open that never established ever
                        // left this host, and whether the remote answered.
                        util::log_write(
                            "info",
                            &format!(
                                "session open granted: chan={} target={} (pid={})",
                                chan.ordinal(),
                                String::from_utf8_lossy(&target),
                                conns[i].peer_pid.map_or_else(|| "?".to_string(), |p| p.to_string()),
                            ),
                        );
                        conns[i].session = Some(IpcSession {
                            chan,
                            target,
                            confirmed: false,
                            queued: Vec::new(),
                            open_sends: 0,
                            last_open_send: None,
                            resume: crate::remote::resume::SessionResume::INITIAL,
                        });
                        let ack = MuxSessionOpenAck::Granted { ordinal: chan.ordinal() };
                        let _ = send_mux_frame(
                            &mut conns[i],
                            MuxTag::SessionOpenAck,
                            &ack.encode(),
                        );
                        // The wire OPEN goes out in this iteration's session
                        // send pass below.
                    }
                    MuxSessionVerb::Msg(bytes) => {
                        if let Some(s) = conns[i].session.as_mut() {
                            if s.confirmed {
                                send_session_wire(
                                    &mut conn,
                                    &mut fragmenter,
                                    s.chan,
                                    SESSION_WIRE_DATA,
                                    &bytes,
                                );
                            } else {
                                // posh#284: once an OPEN is on the wire, a
                                // message rides right behind it; it stays
                                // queued, for the confirm flush and the next
                                // OPEN retransmit.
                                if eager_open && s.open_sends > 0 {
                                    send_session_wire(
                                        &mut conn,
                                        &mut fragmenter,
                                        s.chan,
                                        SESSION_WIRE_DATA,
                                        &bytes,
                                    );
                                }
                                s.queued.push(bytes);
                            }
                        }
                    }
                    MuxSessionVerb::ForwardAdd(payload) => {
                        // FDR 0023: bind every listener or none. A bind
                        // failure, and a far end already known not to serve
                        // the kind, are answered at once; a success is
                        // answered once the far end has said it serves the
                        // kind (bounded — see `pending_forward_acks`). The
                        // answer never waits on more than that, so a missing
                        // ack means a daemon too old to know the verb.
                        let bound = match forward::decode_specs(&payload) {
                            None => Err("malformed forward request".to_string()),
                            Some(_) if conns[i].holds_forwards => {
                                Err("this invocation already registered its forwards".to_string())
                            }
                            Some(_) if remote_forward == Some(false) => {
                                Err(forward_unsupported_text(remote_ident.as_ref()))
                            }
                            Some(specs) => forward::bind_all(&specs, conns[i].conn_id),
                        };
                        let ack = match bound {
                            Ok(bound) => {
                                for l in &bound {
                                    util::log_write(
                                        "info",
                                        &format!(
                                            "forward {} -> {} set up (pid={})",
                                            l.spec.bind_label(),
                                            l.spec.target_label(),
                                            conns[i]
                                                .peer_pid
                                                .map_or_else(|| "?".to_string(), |p| p.to_string()),
                                        ),
                                    );
                                }
                                listeners.extend(bound);
                                conns[i].holds_forwards = true;
                                state.add_hold();
                                log_ref_change("+forward-hold", conns[i].peer_pid, &state);
                                if remote_forward == Some(true) {
                                    Some(ForwardAck { ok: true, text: String::new() })
                                } else {
                                    // The far end has not answered yet: the
                                    // ack waits for it (the pass above), so
                                    // "it does not serve forwarding" is the
                                    // request's error, not a later surprise.
                                    pending_forward_acks.push((
                                        conns[i].conn_id,
                                        now.saturating_add(FORWARD_ANSWER_WAIT_MS),
                                    ));
                                    None
                                }
                            }
                            Err(text) => {
                                util::log_write("warn", &format!("forward request refused: {text}"));
                                Some(ForwardAck { ok: false, text })
                            }
                        };
                        if let Some(ack) = ack {
                            let _ =
                                send_mux_frame(&mut conns[i], MuxTag::ForwardAck, &ack.encode());
                        }
                    }
                    MuxSessionVerb::Close(payload) => {
                        if let Some(s) = conns[i].session.take() {
                            routes.remove(&s.chan);
                            pending_closes.push(PendingClose {
                                chan: s.chan,
                                payload,
                                sends: 0,
                                last_send: None,
                            });
                            if conns[i].holds_ref {
                                conns[i].holds_ref = false;
                                let was = state.serviceable();
                                state.unref(now);
                                log_ref_change("-ipc-close", conns[i].peer_pid, &state);
                                if was && !state.serviceable() {
                                    agent_mux
                                        .queue_records(&close_agent_channels(&mut proxy));
                                }
                            }
                        }
                    }
                    MuxSessionVerb::Keep(payload) => {
                        let was = state.serviceable();
                        let ack = apply_keep(
                            &mut state,
                            KeepRequest::decode(&payload),
                            proxy.is_some(),
                            conns[i].peer_pid,
                            now,
                            util::unix_now_ms(),
                        );
                        if was && !state.serviceable() {
                            agent_mux.queue_records(&close_agent_channels(&mut proxy));
                        }
                        let _ = send_mux_frame(&mut conns[i], MuxTag::KeepAck, &ack.encode());
                    }
                }
            }
        }

        // The keep's time ran out, by either clock (the loop wakes at least
        // every second, which is the precision promised).
        if state.keep_due(now, util::unix_now_ms()) {
            let until = state.keep_until().unwrap_or_default();
            let was = state.serviceable();
            state.end_keep(now);
            util::log_write(
                "info",
                &format!("agent keep ended: its time ran out (it was until {})", utc_ms_label(until)),
            );
            if was && !state.serviceable() {
                agent_mux.queue_records(&close_agent_channels(&mut proxy));
            }
        }

        // Linger expiry — checked AFTER IPC processing so a ref queued on a
        // just-accepted conn lands before the exit decision (the zero-linger
        // spawner race).
        if state.should_exit(now) {
            util::log_write("info", "mux daemon: linger expired");
            break;
        }

        // posh#162 dead-wire verdict → reconnect. Wire-scoped state is torn
        // down ONCE at the verdict (a fresh AEAD key + fresh remote make it
        // meaningless), but M2 session channels are RETAINED across the
        // reconnect (posh durability): each is reset to unconfirmed with its
        // ref kept, so the open-until-confirmed pass re-drives its OPEN with
        // the stored target on the new wire and re-attaches to the surviving
        // remote session daemon. The client is sent nothing — frames stall,
        // its "Last contact N ago" banner counts up, and the reattach repaint
        // clears it (mosh-parity; a wire blip is invisible, exactly as on the
        // baseline per-invocation UDP path). Agent-only refs likewise stay
        // held — refs are what the reconnect serves. A remote that never
        // answers the re-OPEN is caught by the open-timeout give-up below (a
        // real SessionClose the client then exits on).
        if reconnect.is_none() && liveness.dead(now) {
            util::log_write(
                "warn",
                &format!(
                    "mux wire dead: probe unanswered (heard {}ms ago): reconnecting",
                    now.saturating_sub(last_heard)
                ),
            );
            let _ = close_agent_channels(&mut proxy);
            agent_mux = AgentChannelMux::new_client();
            // RFC 0017 §8: forwarded connections do not survive a rebuilt
            // transport — their far halves died with the old remote. The
            // LISTENERS stay, unpolled until the new far end has said it
            // serves the kind, so a connection made meanwhile simply waits.
            if fwd_pump.len() > 0 {
                util::log_write(
                    "info",
                    &format!("{} forwarded connection(s) closed with the dead wire", fwd_pump.len()),
                );
            }
            fwd_pump.close_all();
            fwd_mux = forward::ForwardMux::new_client();
            remote_forward = None;
            fragmenter = sync::Fragmenter::new();
            assembly = sync::FragmentAssembly::new();
            routes.clear();
            pending_closes.clear();
            remote_ident = None;
            for c in &mut conns {
                let Some(s) = c.session.as_mut() else {
                    continue;
                };
                // Retain-and-reset: the open-until-confirmed pass re-drives
                // this OPEN with s.target on the fresh wire. Re-arm the route
                // that routes.clear() above wiped (this MUST run after that
                // clear), give it a fresh retransmit budget, and fire the OPEN
                // on the first post-reconnect iteration. holds_ref stays true
                // — the ref keeps the daemon alive to reattach.
                s.confirmed = false;
                s.open_sends = 0;
                s.last_open_send = None;
                routes.insert(s.chan, c.conn_id);
            }
            conn_state = MuxConnState::Reconnecting;
            liveness.heard(); // no re-verdicts while the reconnect runs
            reconnect = Some(Reconnect { attempt: 0, next_try: now });
        }
        if let Some(r) = &mut reconnect {
            if now >= r.next_try {
                match reestablish() {
                    Ok(new_conn) => {
                        let peer = new_conn
                            .remote()
                            .map_or_else(|| "unknown".to_string(), |a| a.to_string());
                        util::log_write(
                            "info",
                            &format!("mux wire reconnected peer={peer} (attempt {})", r.attempt),
                        );
                        conn = new_conn;
                        // A fresh engine for the fresh wire (RFC 0017 §8):
                        // nothing the old wire said may name a channel here.
                        fwd_mux = forward::ForwardMux::new_client();
                        conn_state = MuxConnState::Connected;
                        reconnect = None;
                        // A fresh wire: immediate first heartbeat (which
                        // re-requests the cleared ident) and a fresh silence
                        // grace before any new probe. now_ms(), not `now`:
                        // the establish above can take seconds (ssh), and a
                        // stale reading would eat into the grace.
                        last_send = None;
                        last_heard = now_ms();
                        liveness.heard();
                    }
                    Err(e) => {
                        util::log_write(
                            "warn",
                            &format!("mux reconnect attempt {} failed: {e}", r.attempt),
                        );
                        r.attempt = r.attempt.saturating_add(1);
                        r.next_try = now.saturating_add(reconnect_backoff_ms(r.attempt));
                    }
                }
            }
        }
        if reconnect.is_some() {
            // No wire to send on: skip the send passes. The IPC surface
            // above keeps serving (hellos answer `reconnecting`, refs land).
            continue;
        }

        // Sends, §4.1 order: session-channel maintenance first (open
        // retransmits until confirmed, pending closes on the RTO cadence),
        // then the heartbeat, then agent instructions.
        let now = now_ms();
        let mut expired: Vec<u64> = Vec::new();
        for c in &mut conns {
            if let Some(s) = c.session.as_mut() {
                if !s.confirmed {
                    if s.open_sends >= SESSION_OPEN_RETRANSMITS_MAX {
                        // Exhausted: the remote never answered (dead peer,
                        // or a pre-M2 remote that ignores session
                        // channels). Surface the failure instead of
                        // retransmitting-then-hanging forever.
                        expired.push(c.conn_id);
                        continue;
                    }
                    if s.last_open_send.is_none_or(|t| {
                        now.saturating_sub(t) >= open_resend_interval(s.open_sends, conn.rto(), fast_establish)
                    }) {
                        s.open_sends += 1;
                        s.last_open_send = Some(now);
                        // posh#211: the first send only — the retransmit
                        // count rides the confirm / drop / timeout line.
                        if s.open_sends == 1 {
                            util::log_write(
                                "info",
                                &format!("session OPEN sent on the wire: chan={}", s.chan.ordinal()),
                            );
                        }
                        // The OPEN carries the resume cursor (posh#162 + this
                        // change): INITIAL on the initial open (bare target,
                        // byte-identical), else the frame ceiling + the
                        // daemon-applied input offset + the echo-ack offset, so
                        // the fresh remote endpoint continues every durable
                        // stream instead of restarting it.
                        let (chan, body) = (
                            s.chan,
                            crate::remote::resume::encode_open(&s.target, s.resume),
                        );
                        send_session_wire(
                            &mut conn,
                            &mut fragmenter,
                            chan,
                            SESSION_WIRE_OPEN,
                            &body,
                        );
                        // posh#284: the remote links the session on its
                        // first DATA, so the newest message rides right
                        // after every OPEN instead of waiting for the
                        // confirm. A DATA ahead of its OPEN is dropped by
                        // the remote as a straggler, so this is safe
                        // against reordering and against an older remote.
                        if eager_open {
                            if let Some(newest) = s.queued.last() {
                                send_session_wire(
                                    &mut conn,
                                    &mut fragmenter,
                                    chan,
                                    SESSION_WIRE_DATA,
                                    newest,
                                );
                            }
                        }
                    }
                }
            }
        }
        // Exhausted opens: tell the client (SessionClose ⇒ its fallback
        // cue), free the channel slot and ref, and owe the wire a CLOSE in
        // case the remote half-opened. Exactly the wire-CLOSE teardown,
        // driven by timeout instead of an answer.
        for id in expired {
            let Some(c) = conns.iter_mut().find(|c| c.conn_id == id) else {
                continue;
            };
            let Some(s) = c.session.take() else { continue };
            routes.remove(&s.chan);
            pending_closes.push(PendingClose {
                chan: s.chan,
                payload: Vec::new(),
                sends: 0,
                last_send: None,
            });
            let close = MuxSessionClose {
                remote: true,
                payload: b"session open timed out (no answer from the remote peer)".to_vec(),
            };
            let _ = send_mux_frame(c, MuxTag::SessionClose, &close.encode());
            util::log_write(
                "warn",
                &format!(
                    "session open timed out (no answer from the remote peer): chan={} after {} OPEN send(s)",
                    s.chan.ordinal(),
                    s.open_sends
                ),
            );
            if c.holds_ref {
                c.holds_ref = false;
                let was = state.serviceable();
                state.unref(now);
                log_ref_change("-open-timeout", c.peer_pid, &state);
                if was && !state.serviceable() {
                    agent_mux.queue_records(&close_agent_channels(&mut proxy));
                }
            }
        }
        pending_closes.retain_mut(|p| {
            if p.last_send
                .is_none_or(|t| now.saturating_sub(t) >= conn.rto())
            {
                p.sends += 1;
                p.last_send = Some(now);
                send_session_wire(
                    &mut conn,
                    &mut fragmenter,
                    p.chan,
                    SESSION_WIRE_CLOSE,
                    &p.payload,
                );
            }
            p.sends < SESSION_CLOSE_RETRANSMITS
        });
        // posh#273: an agent-service change is logged here, once, whatever
        // path moved the refcount, and sent to the host at once (a heartbeat
        // now) so its status and log say why its requests fail.
        let service = agent_service(&state, proxy.is_some());
        let service_changed = last_service != Some(service);
        if service_changed {
            util::log_write("info", &agent_service_change_line(service, &state));
            last_service = Some(service);
        }
        let session_due = service_changed
            || last_send.is_none_or(|t| now.saturating_sub(t) >= HEARTBEAT_INTERVAL);
        // The RFC 0013 ident request doubles as the posh#162 liveness probe:
        // it rides until the ident is held AND whenever the wire is in doubt
        // (a held ident does not prove the wire is still alive).
        let probing = liveness.probe_due(now, last_heard);
        let session =
            session_due.then(|| heartbeat_message(remote_ident.is_none() || probing, service));
        if session.is_some() {
            last_send = Some(now);
        }
        for (chan, payload) in
            crate::remote::agent::iteration_sends(session, Some(&mut agent_mux), now, conn.rto())
        {
            let wire = channel::seal_on(true, chan, &payload);
            for frag in fragmenter.make_fragments(&wire, sync::FRAGMENT_CONTENTS_MAX) {
                let _ = conn.send(&frag.to_bytes());
            }
        }
        // Forward data last, bounded per drain (RFC 0017 §4.4): session
        // messages went out above as they arrived, so a transfer never sits
        // in front of a keystroke for more than one drain.
        for (chan, payload) in fwd_mux.outgoing(now, conn.rto()) {
            let wire = channel::seal_on(true, chan, &payload);
            for frag in fragmenter.make_fragments(&wire, sync::FRAGMENT_CONTENTS_MAX) {
                let _ = conn.send(&frag.to_bytes());
            }
        }
    }
}

/// Seals one M2 session-channel instruction — the 1-byte wire micro-envelope
/// kind + body — and sends its fragments. The single seam every session
/// send goes through, on BOTH ends of the connection (the local daemon here,
/// the remote channel-table peer in `server.rs`).
pub(crate) fn send_session_wire(
    conn: &mut Connection,
    fragmenter: &mut sync::Fragmenter,
    chan: channel::ChannelId,
    kind: u8,
    body: &[u8],
) {
    let mut payload = Vec::with_capacity(1 + body.len());
    payload.push(kind);
    payload.extend_from_slice(body);
    crate::remote::server::send_on_channel(conn, fragmenter, chan, &payload, true);
}

// ---------------------------------------------------------------------------
// The client half (M1 Task 4, design doc "Lifecycle" spawn): ensure the
// endpoint for a destination — connect-or-spawn, the §6 hello handshake with
// the variant-socket retry, then hold the invocation's session ref.

/// How long the client waits for the daemon's `MuxHelloAck`. A freshly
/// spawned daemon answers only after its ssh bootstrap completes, so this
/// bounds the stall a cold spawn can impose on an invocation before the
/// per-connection fallback kicks in; a warm endpoint answers at once.
const HELLO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Bounded connect-retry budget after a spawn. The socket is bound before
/// [`run_daemon`] forks (and a lost race means the winner's bind already
/// happened or is imminent), so the endpoint is normally connectable at
/// once — the retries cover the narrow window where a racing winner is a
/// beat away from `bind`, or has just reclaimed a stale socket.
const CONNECT_ATTEMPTS: u32 = 20;
const CONNECT_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(25);

/// [`bind_or_probe`]'s bounded liveness retry for a CONTENDED socket: a
/// cold-start loser that finds a node already at the path retries the connect
/// probe before concluding the socket is dead. A live winner (bound, so
/// connectable via the listen backlog even before it reaches `accept`) answers
/// within a beat; a genuine crash leftover never does. This closes the
/// concurrent cold-start window where the loser would otherwise clobber the
/// winner's socket and spawn a duplicate daemon. The budget (~50ms worst case)
/// stays well under the loser's own post-spawn `CONNECT_ATTEMPTS` backoff.
const PROBE_ATTEMPTS: u32 = 10;
const PROBE_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(5);

/// The client's live claim on a mux endpoint: holds the IPC connection
/// carrying this invocation's `MuxSessionRef` open for the invocation's
/// lifetime. Drop closes the socket, which IS the unref (daemon-side
/// auto-unref on disconnect) — there is no explicit release verb, so a
/// crashed client can never pin the refcount.
pub struct MuxHandle {
    /// The IPC connection. Idle after the handshake on the agent-only (M1)
    /// path — closing it is the unref — and the session transport on the
    /// M2 path after [`open_session`](Self::open_session).
    conn: UnixStream,
    /// Frame reassembly for the post-handshake protocol (M2 session
    /// traffic); carries any bytes read past the acks.
    buf: MuxFrameBuffer,
    state: MuxConnState,
    key: String,
    /// The agent source the endpoint reported in its hello ack, whatever
    /// this invocation resolved: the daemon keeps its own (it inherited its
    /// spawner's resolution; restarting it is the only way to change).
    /// `None` is a session-only endpoint. This is the ONE route the fact
    /// travels — [`source_warning`] derives the divergence report from it,
    /// and [`forwards_agent`](Self::forwards_agent) the export decision.
    endpoint_source: Option<PathBuf>,
}

impl MuxHandle {
    /// The endpoint's connection state as reported by its `MuxHelloAck`.
    pub fn state(&self) -> MuxConnState {
        self.state
    }

    /// The destination key the endpoint reported (the variant key when the
    /// §6 mismatch path was taken).
    pub fn key(&self) -> &str {
        &self.key
    }

    /// The agent source this endpoint forwards, as it reported it; `None` on
    /// a session-only endpoint.
    pub fn endpoint_source(&self) -> Option<&Path> {
        self.endpoint_source.as_deref()
    }

    /// Whether this endpoint can forward an agent at all. A session-only
    /// endpoint answers every agent OPEN with FAIL, so a session born
    /// alongside one must NOT be pointed at `<base>/agent/sock` — see
    /// [`session_agent_export`].
    pub fn forwards_agent(&self) -> bool {
        self.endpoint_source.is_some()
    }

    /// M2: opens this invocation's session channel to `target` over the
    /// handle's IPC connection, consuming the handle into the
    /// [`MuxSessionTransport`] the client loop drives. A refusal or timeout
    /// is an `Err` — the caller's cue to fall back to a per-invocation
    /// connection (the handle is gone either way; the fallback path re-runs
    /// `apply_mux_gate` semantics on its own connection).
    pub fn open_session(mut self, target: &str) -> Result<MuxSessionTransport> {
        use std::io::Write;
        self.conn
            .write_all(&encode_mux_frame(MuxTag::SessionOpen, target.as_bytes()))?;
        let frame = await_frame(
            &mut self.conn,
            &mut self.buf,
            HELLO_TIMEOUT,
            MuxTag::SessionOpenAck,
        )?;
        match MuxSessionOpenAck::decode(&frame.payload) {
            Some(MuxSessionOpenAck::Granted { .. }) => {
                self.conn.set_nonblocking(true)?;
                Ok(MuxSessionTransport {
                    handle: self,
                    srtt_ms: 0,
                    bytes_tx: 0,
                    bytes_rx: 0,
                    established: false,
                })
            }
            Some(MuxSessionOpenAck::Refused { reason }) => {
                Err(util::Error::Msg(format!("mux session refused: {reason}")))
            }
            None => Err(util::Error::from("mux session ack malformed")),
        }
    }
}

/// What one [`MuxSessionTransport::next_event`] poll surfaced.
#[derive(Debug, PartialEq, Eq)]
pub enum MuxSessionEvent {
    /// One whole encoded `ServerFrame` (the srtt hint already consumed).
    Frame(Vec<u8>),
    /// The channel closed (remote daemon exit / endpoint teardown); the
    /// payload is the exit-status path's bytes, possibly empty.
    Closed(Vec<u8>),
    /// FDR 0012 §3.1: the remote bridge re-homed this viewport onto another
    /// session, whose wire target (`[group/]session`) this carries. The
    /// client does NOT re-open — the bridge already re-homed and its frames
    /// are flowing — it records where it now is.
    Switched(String),
}

/// The M2 client-side transport: whole assembled messages over the mux IPC
/// socket, in place of a per-invocation UDP connection. Pacing numbers come
/// from the srtt hint each `SessionFrame` carries (the foreground process no
/// longer owns a socket to measure), shaped by the same clamps as
/// `datagram.rs` so the prediction engine and send cadence behave
/// identically.
pub struct MuxSessionTransport {
    handle: MuxHandle,
    srtt_ms: u32,
    bytes_tx: u64,
    bytes_rx: u64,
    /// At least one frame arrived: the channel reached the remote daemon.
    /// A close BEFORE this is a failed establishment (remote refusal, dead
    /// peer, open timeout) — the client's per-invocation fallback cue, as
    /// opposed to a genuine session ending.
    established: bool,
}

impl MuxSessionTransport {
    pub fn raw_fd(&self) -> std::os::unix::io::RawFd {
        self.handle.conn.as_raw_fd()
    }

    /// The endpoint's connection state when this channel was opened.
    pub fn endpoint_state(&self) -> MuxConnState {
        self.handle.state()
    }

    /// Sends one encoded `ClientMessage` as a `SessionMsg` frame.
    pub fn send_msg(&mut self, message: &[u8]) {
        use std::io::Write;
        let frame = encode_mux_frame(MuxTag::SessionMsg, message);
        self.bytes_tx += frame.len() as u64;
        let _ = self.handle.conn.write_all(&frame);
    }

    /// Drains the (non-blocking) socket and returns the next event, `None`
    /// when the socket runs dry. A dead daemon surfaces as `Closed`.
    pub fn next_event(&mut self) -> Option<MuxSessionEvent> {
        use std::io::Read;
        loop {
            match self.handle.buf.next() {
                Ok(Some(frame)) => match frame.tag {
                    MuxTag::SessionFrame => {
                        if let Some((srtt, body)) = decode_session_frame(&frame.payload) {
                            self.srtt_ms = srtt;
                            self.established = true;
                            return Some(MuxSessionEvent::Frame(body.to_vec()));
                        }
                    }
                    MuxTag::SessionClose => {
                        let payload = MuxSessionClose::decode(&frame.payload)
                            .map(|c| c.payload)
                            .unwrap_or_default();
                        return Some(MuxSessionEvent::Closed(payload));
                    }
                    MuxTag::SessionSwitched => {
                        return Some(MuxSessionEvent::Switched(
                            String::from_utf8_lossy(&frame.payload).into_owned(),
                        ));
                    }
                    _ => {}
                },
                Ok(None) => {}
                Err(_) => return Some(MuxSessionEvent::Closed(Vec::new())),
            }
            let mut tmp = [0u8; 4096];
            match self.handle.conn.read(&mut tmp) {
                Ok(0) => return Some(MuxSessionEvent::Closed(Vec::new())),
                Ok(n) => {
                    self.bytes_rx += n as u64;
                    self.handle.buf.feed(&tmp[..n]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return None,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return Some(MuxSessionEvent::Closed(Vec::new())),
            }
        }
    }

    /// Whether any frame ever arrived — a close before this is a failed
    /// establishment, not a session ending.
    pub fn established(&self) -> bool {
        self.established
    }

    /// The connection's smoothed RTT as last hinted by a frame (ms).
    pub fn srtt(&self) -> f64 {
        self.srtt_ms as f64
    }

    /// The RTO analog, `datagram.rs`'s clamp shape over the hinted srtt.
    pub fn rto(&self) -> u64 {
        ((self.srtt_ms as u64).saturating_mul(2)).clamp(50, 1000)
    }

    /// mosh's send interval over the hinted srtt (`datagram.rs` clamps).
    pub fn send_interval(&self) -> u64 {
        ((self.srtt_ms as f64 / 2.0).ceil() as u64).clamp(20, 250)
    }

    pub fn bytes_tx(&self) -> u64 {
        self.bytes_tx
    }

    pub fn bytes_rx(&self) -> u64 {
        self.bytes_rx
    }
}

/// `[user@]host` split at the LAST `@` (ssh's rule — the same byte
/// [`bootstrap`](crate::remote::sshwrap::bootstrap)'s fallback host uses).
/// An empty user (`@host`) counts as absent.
fn split_dest(dest: &str) -> (Option<&str>, &str) {
    match dest.rsplit_once('@') {
        Some(("", host)) => (None, host),
        Some((user, host)) => (Some(user), host),
        None => (None, dest),
    }
}

/// The §6 stamp-mismatch socket variant: `<key>.<ver>`, with the stamp
/// rendered slug-safe so the variant stays a single path component. A client
/// finding an endpoint on a different stamp starts a fresh daemon here and
/// leaves the old one to drain — never negotiates down.
fn variant_key(key: &str) -> String {
    format!("{key}.{}", sanitize_id(MUX_PROTO_STAMP))
}

/// Ensure a live, stamp-matching mux endpoint for ssh destination `dest`
/// (`[user@]host`) and claim a session ref on it: computes the destination
/// key, connects to `mux/<key>.sock` (spawning [`run_daemon`] when absent or
/// stale; a lost spawn race defers to the winner), performs the hello
/// handshake — a stamp mismatch retries once on the `<key>.<ver>` variant
/// socket — and sends `MuxSessionRef`. The returned [`MuxHandle`] must be
/// held for the invocation's lifetime; dropping it is the unref.
///
/// The [`EndpointRequest`]'s `agent_source` is the invocation's FDR
/// 0004-resolved local agent socket, inherited by a daemon this call spawns
/// (design doc "Security"). Its `seed` (posh#198, from
/// [`seed_cold_endpoint`]) is consumed by the first daemon this call spawns,
/// if any; a spawn that loses the bind race leaves the seeded remote to time
/// out on its own.
pub fn ensure_mux(req: EndpointRequest) -> Result<MuxHandle> {
    let EndpointRequest {
        dest,
        family,
        port_range,
        agent_source,
        seed,
    } = req;
    let key = endpoint_key(&dest, family, port_range.as_deref());
    let dir = mux_dir()?;
    let mut seed = seed;
    let mut spawn = |k: &str| {
        run_daemon(
            k,
            EndpointRequest {
                dest: dest.clone(),
                family,
                port_range: port_range.clone(),
                agent_source: agent_source.clone(),
                seed: seed.take(),
            },
        )
    };
    let handle = ensure_mux_conn(&dir, &key, &mut spawn, HELLO_TIMEOUT)?;
    // The endpoint may be on its §6 variant socket: the spelling belongs to
    // the socket the handle actually reached.
    note_spelling(&mux_socket_path_in(&dir, handle.key()), &dest);
    if let Some(warning) = source_warning(
        handle.key(),
        handle.endpoint_source(),
        agent_source.as_deref(),
    ) {
        eprintln!("{warning}");
    }
    Ok(handle)
}

/// The seam behind [`ensure_mux`]: explicit mux dir and spawn action, so the
/// whole connect/spawn/hello/variant/ref ladder is tested in-process against
/// a [`mux_loop`] thread instead of a forked daemon. The endpoint's own
/// agent source rides back on the handle; comparing it against what the
/// invocation resolved is [`ensure_mux`]'s job, not this ladder's.
fn ensure_mux_conn(
    dir: &Path,
    key: &str,
    spawn: &mut dyn FnMut(&str) -> Result<MuxSpawn>,
    hello_timeout: std::time::Duration,
) -> Result<MuxHandle> {
    let (stream, buf, ack) = connect_matching(dir, key, spawn, hello_timeout)?;
    claim_ref(stream, buf, ack, hello_timeout)
}

/// Connect-or-spawn + hello against the endpoint for `key`, on a stamp this
/// build speaks: the shared front half of claiming a session ref
/// ([`ensure_mux_conn`]) and of registering forwards
/// ([`ensure_forwards_conn`]). A stamp mismatch retries once on the
/// `<key>.<ver>` variant socket (RFC 0011 §6).
fn connect_matching(
    dir: &Path,
    key: &str,
    spawn: &mut dyn FnMut(&str) -> Result<MuxSpawn>,
    hello_timeout: std::time::Duration,
) -> Result<(UnixStream, MuxFrameBuffer, MuxHelloAck)> {
    let (stream, buf, ack) = connect_and_hello(dir, key, spawn, hello_timeout)?;
    if ack.stamp == MUX_PROTO_STAMP {
        return Ok((stream, buf, ack));
    }
    // RFC 0011 §6: never negotiate down. The endpoint told us ITS stamp; we
    // start a fresh daemon on the variant socket and let the old one drain.
    let variant = variant_key(key);
    util::log_write(
        "warn",
        &format!(
            "mux endpoint {key} speaks {:?} (ours: {MUX_PROTO_STAMP}); starting variant {variant}",
            ack.stamp
        ),
    );
    let (stream, buf, ack) = connect_and_hello(dir, &variant, spawn, hello_timeout)?;
    if ack.stamp != MUX_PROTO_STAMP {
        return Err(util::Error::Msg(format!(
            "mux variant endpoint {variant} still speaks {:?} (ours: {MUX_PROTO_STAMP})",
            ack.stamp
        )));
    }
    Ok((stream, buf, ack))
}

// ---------------------------------------------------------------------------
// The client half of forwarding (FDR 0023): register an invocation's `-L`
// forwards with the destination's endpoint and hold them.

/// How long the daemon holds a forward request's ack for the far end to say
/// whether it serves forwarding (RFC 0017 §7). Normally milliseconds after
/// the wire comes up; past this the request is acked anyway — the wire is
/// down or slow, and connections wait in the listen queue for it.
const FORWARD_ANSWER_WAIT_MS: u64 = 4_000;

/// How long the client waits for the daemon's `ForwardAck`: the daemon's own
/// bounded wait ([`FORWARD_ANSWER_WAIT_MS`]) plus slack. Anything slower is
/// a daemon that does not know the verb.
const FORWARD_ACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// An invocation's live `-L` forwards: the IPC connection whose lifetime IS
/// theirs. Dropping it (or the process dying) closes the listeners and
/// aborts their connections — no release verb, as with a session ref.
pub struct ForwardHandle {
    conn: UnixStream,
    buf: MuxFrameBuffer,
}

/// What a [`ForwardHandle`] hears from its endpoint.
#[derive(Debug, PartialEq, Eq)]
pub enum ForwardEvent {
    /// A line for the user. `fatal`: the forwards are gone for good.
    Notice { fatal: bool, text: String },
    /// The endpoint went away, and the forwards with it.
    EndpointGone,
}

impl ForwardHandle {
    /// Blocks until the endpoint says something, the endpoint goes away, or
    /// `timeout` passes (`None`). The `-N` loop wakes on the timeout to
    /// check for its own termination signal.
    pub fn next_event(&mut self, timeout: std::time::Duration) -> Option<ForwardEvent> {
        use std::io::Read;
        let _ = self.conn.set_read_timeout(Some(timeout));
        loop {
            match self.buf.next() {
                Ok(Some(frame)) if frame.tag == MuxTag::ForwardNotice => {
                    let (fatal, text) = frame.payload.split_first()?;
                    return Some(ForwardEvent::Notice {
                        fatal: *fatal != 0,
                        text: String::from_utf8_lossy(text).into_owned(),
                    });
                }
                Ok(Some(_)) => continue,
                Ok(None) => {}
                Err(_) => return Some(ForwardEvent::EndpointGone),
            }
            let mut tmp = [0u8; 512];
            match self.conn.read(&mut tmp) {
                Ok(0) => return Some(ForwardEvent::EndpointGone),
                Ok(n) => self.buf.feed(&tmp[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::Interrupted
                    ) =>
                {
                    return None
                }
                Err(_) => return Some(ForwardEvent::EndpointGone),
            }
        }
    }
}

/// Ensure the endpoint for `req.dest` and have it listen for `specs`,
/// returning the handle that holds them. All or nothing: one address that
/// cannot be bound means no forwards and an `Err` naming it. Unlike
/// [`ensure_mux`] this claims no session ref — a forward keeps the
/// endpoint's connection, never its agent service (FDR 0023).
pub fn ensure_forwards(req: EndpointRequest, specs: &[forward::ForwardSpec]) -> Result<ForwardHandle> {
    let EndpointRequest {
        dest,
        family,
        port_range,
        agent_source,
        seed,
    } = req;
    let key = endpoint_key(&dest, family, port_range.as_deref());
    let dir = mux_dir()?;
    let mut seed = seed;
    let mut spawn = |k: &str| {
        run_daemon(
            k,
            EndpointRequest {
                dest: dest.clone(),
                family,
                port_range: port_range.clone(),
                agent_source: agent_source.clone(),
                seed: seed.take(),
            },
        )
    };
    ensure_forwards_conn(&dir, &key, &mut spawn, HELLO_TIMEOUT, FORWARD_ACK_TIMEOUT, specs)
}

/// The seam behind [`ensure_forwards`], testable in-process like
/// [`ensure_mux_conn`].
fn ensure_forwards_conn(
    dir: &Path,
    key: &str,
    spawn: &mut dyn FnMut(&str) -> Result<MuxSpawn>,
    hello_timeout: std::time::Duration,
    ack_timeout: std::time::Duration,
    specs: &[forward::ForwardSpec],
) -> Result<ForwardHandle> {
    use std::io::Write;
    let (mut stream, mut buf, ack) = connect_matching(dir, key, spawn, hello_timeout)?;
    stream.write_all(&encode_mux_frame(
        MuxTag::ForwardAdd,
        &forward::encode_specs(specs),
    ))?;
    let frame = await_frame(&mut stream, &mut buf, ack_timeout, MuxTag::ForwardAck)
        .map_err(|e| {
            util::Error::Msg(format!(
                "the running mux endpoint {} did not answer the forward request ({e}); \
                 an endpoint started by an older posh cannot forward — it exits about a \
                 minute after its last session ends, then retry",
                ack.key
            ))
        })?;
    let reply = ForwardAck::decode(&frame.payload)
        .ok_or_else(|| util::Error::from("malformed forward ack"))?;
    if !reply.ok {
        return Err(util::Error::Msg(reply.text));
    }
    Ok(ForwardHandle { conn: stream, buf })
}

// ---------------------------------------------------------------------------
// The client half of the keep (FDR 0014, posh#273).

/// How long `posh agent keep` waits for the endpoint's `KeepAck`. A daemon
/// that knows the verb answers in one loop iteration.
const KEEP_ACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// What one keep request came to.
#[derive(Debug, PartialEq, Eq)]
pub enum KeepOutcome {
    Answered(KeepAck),
    /// No endpoint answers for the destination, and none was started (the
    /// `off` path never starts one).
    NoEndpoint,
}

/// `posh agent keep [user@]HOST DURATION|off` on the endpoints already
/// running for `dest` — every one, whatever its family, port range or §6
/// variant (an attach with `-4` has its own endpoint, and a keep that
/// missed it would leave two endpoints contesting `agent/sock`). Each
/// answers for itself; empty when none runs. `duration_ms` 0 is `off`.
pub fn keep_running(dest: &str, duration_ms: u64) -> Result<Vec<(String, Result<KeepOutcome>)>> {
    let dir = mux_dir()?;
    Ok(live_keys_for_dest(&dir, dest)
        .into_iter()
        .map(|key| {
            let outcome = keep_conn(
                &dir,
                &key,
                None,
                HELLO_TIMEOUT,
                KEEP_ACK_TIMEOUT,
                KeepRequest { duration_ms },
            );
            (key, outcome)
        })
        .collect())
}

/// `posh agent keep [user@]HOST DURATION` when no endpoint runs for the
/// host: start the default one for `req.dest` (as [`ensure_forwards`] does)
/// and keep agent service on for `duration_ms`. Claims no ref: the keep
/// outlives this call.
pub fn keep_new(req: EndpointRequest, duration_ms: u64) -> Result<KeepOutcome> {
    let EndpointRequest {
        dest,
        family,
        port_range,
        agent_source,
        seed,
    } = req;
    let key = endpoint_key(&dest, family, port_range.as_deref());
    let dir = mux_dir()?;
    let mut seed = seed;
    let mut spawn = |k: &str| {
        run_daemon(
            k,
            EndpointRequest {
                dest: dest.clone(),
                family,
                port_range: port_range.clone(),
                agent_source: agent_source.clone(),
                seed: seed.take(),
            },
        )
    };
    keep_conn(
        &dir,
        &key,
        Some(&mut spawn),
        HELLO_TIMEOUT,
        KEEP_ACK_TIMEOUT,
        KeepRequest { duration_ms },
    )
}

/// The spawn action the connect ladders take (standing in for
/// [`run_daemon`] in tests).
type SpawnEndpoint<'a> = &'a mut dyn FnMut(&str) -> Result<MuxSpawn>;

/// The seam behind [`keep_running`] and [`keep_new`]: with `spawn` the
/// endpoint is started when absent (and the §6 variant tried, as for a
/// ref); without it, `key` itself is asked, and an endpoint not answering
/// there is [`KeepOutcome::NoEndpoint`].
fn keep_conn(
    dir: &Path,
    key: &str,
    spawn: Option<SpawnEndpoint<'_>>,
    hello_timeout: std::time::Duration,
    ack_timeout: std::time::Duration,
    request: KeepRequest,
) -> Result<KeepOutcome> {
    use std::io::Write;
    let (mut stream, mut buf, ack) = match spawn {
        Some(spawn) => connect_matching(dir, key, spawn, hello_timeout)?,
        None => {
            let Ok(mut stream) = UnixStream::connect(mux_socket_path_in(dir, key)) else {
                return Ok(KeepOutcome::NoEndpoint);
            };
            let (buf, ack) = hello_handshake(&mut stream, hello_timeout)?;
            if ack.stamp != MUX_PROTO_STAMP {
                return Ok(KeepOutcome::Answered(KeepAck::Refused {
                    text: format!(
                        "the endpoint {key} speaks {:?}, an older posh (ours: {MUX_PROTO_STAMP}), \
                         and cannot keep; it exits after its last window to the host closes \
                         and its POSH_MUX_PERSIST linger",
                        ack.stamp
                    ),
                }));
            }
            (stream, buf, ack)
        }
    };
    stream.write_all(&encode_mux_frame(MuxTag::Keep, &request.encode()))?;
    let frame = await_frame(&mut stream, &mut buf, ack_timeout, MuxTag::KeepAck).map_err(|e| {
        util::Error::Msg(format!(
            "the running mux endpoint {} did not answer the keep request ({e}); an endpoint \
             started by an older posh cannot keep — it exits after its last window to the \
             host closes and its POSH_MUX_PERSIST linger, then run this again",
            ack.key
        ))
    })?;
    KeepAck::decode(&frame.payload)
        .map(KeepOutcome::Answered)
        .ok_or_else(|| util::Error::from("malformed keep ack"))
}

/// The cold first connect for a FOREGROUND invocation with no terminal
/// takeover (the forward setup, which runs before any takeover): when the
/// endpoint socket for `dest` is not connectable, run its bootstrap ssh here
/// — stdin and stderr are the user's, so a host-key or password prompt is
/// answered — and return the report to seed the daemon with. `None` when an
/// endpoint already answers. The [`seed_cold_endpoint`] of the plain path.
pub fn seed_cold_endpoint_foreground(
    dest: &str,
    family: Family,
    port_range: Option<&str>,
) -> Result<Option<SeededEndpoint>> {
    let key = endpoint_key(dest, family, port_range);
    if UnixStream::connect(mux_socket_path(&key)?).is_ok() {
        return Ok(None);
    }
    let opts = seed_ssh_options(
        family,
        port_range.map(str::to_string),
        crate::remote::sshwrap::shared_control_path(),
    );
    let (host, port, key) =
        crate::remote::sshwrap::bootstrap(dest, &agent_tail(dest, family, port_range), &opts, None)?;
    Ok(Some(SeededEndpoint { host, port, key }))
}

/// One connect-or-spawn + hello round for a single socket name. A failed
/// connect (absent, refused, stale) triggers exactly one spawn — whose
/// `AlreadyRunning`/`Spawned` outcomes both mean "a live endpoint is
/// imminent" — followed by the bounded retry-connect.
fn connect_and_hello(
    dir: &Path,
    key: &str,
    spawn: &mut dyn FnMut(&str) -> Result<MuxSpawn>,
    hello_timeout: std::time::Duration,
) -> Result<(UnixStream, MuxFrameBuffer, MuxHelloAck)> {
    let path = mux_socket_path_in(dir, key);
    let mut stream = match UnixStream::connect(&path) {
        Ok(s) => s,
        Err(_) => {
            spawn(key)?;
            retry_connect(&path)?
        }
    };
    let (buf, ack) = hello_handshake(&mut stream, hello_timeout)?;
    Ok((stream, buf, ack))
}

/// The bounded post-spawn backoff: [`CONNECT_ATTEMPTS`] tries,
/// [`CONNECT_RETRY_DELAY`] apart.
fn retry_connect(path: &Path) -> Result<UnixStream> {
    let mut last = None;
    for _ in 0..CONNECT_ATTEMPTS {
        match UnixStream::connect(path) {
            Ok(s) => return Ok(s),
            Err(e) => {
                last = Some(e);
                std::thread::sleep(CONNECT_RETRY_DELAY);
            }
        }
    }
    Err(util::Error::Msg(format!(
        "mux endpoint never became connectable at {}: {}",
        path.display(),
        last.expect("CONNECT_ATTEMPTS > 0")
    )))
}

/// Reads frames (blocking, deadline via the socket read timeout) until one
/// with tag `want` arrives; other frames are skipped, mirroring the daemon's
/// forward-compatibility posture. The shared wait behind the hello ack and
/// the ref ack: any close, error, or timeout is an `Err`, never a silent
/// success. `buf` carries partial bytes between waits on the same stream.
fn await_frame(
    stream: &mut UnixStream,
    buf: &mut MuxFrameBuffer,
    timeout: std::time::Duration,
    want: MuxTag,
) -> Result<MuxFrame> {
    use std::io::Read;
    stream.set_read_timeout(Some(timeout))?;
    loop {
        while let Some(frame) = buf.next()? {
            if frame.tag == want {
                return Ok(frame);
            }
        }
        let mut tmp = [0u8; 256];
        match stream.read(&mut tmp) {
            Ok(0) => {
                return Err(util::Error::Msg(format!(
                    "mux endpoint closed while awaiting {want:?}"
                )))
            }
            Ok(n) => buf.feed(&tmp[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(util::Error::Msg(format!("mux {want:?} read: {e}"))),
        }
    }
}

/// Sends `MuxHello` and awaits the `MuxHelloAck`. Returns the frame buffer
/// alongside the ack so a follow-up wait on the same stream (the ref ack)
/// never loses bytes already read past the hello.
fn hello_handshake(
    stream: &mut UnixStream,
    timeout: std::time::Duration,
) -> Result<(MuxFrameBuffer, MuxHelloAck)> {
    use std::io::Write;
    let hello = MuxHello {
        pid: std::process::id(),
        stamp: MUX_PROTO_STAMP.to_string(),
    };
    stream.write_all(&encode_mux_frame(MuxTag::Hello, &hello.encode()))?;
    let mut buf = MuxFrameBuffer::default();
    let frame = await_frame(stream, &mut buf, timeout, MuxTag::HelloAck)?;
    let ack = MuxHelloAck::decode(&frame.payload)
        .ok_or_else(|| util::Error::from("malformed mux hello ack"))?;
    Ok((buf, ack))
}

/// The `posh mux ls` probe bound: a live daemon answers hello + Status in
/// milliseconds over the unix socket; anything slower is effectively dead.
const LS_STATUS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// What [`mux_ls`] returns when no endpoint sockets exist — exported so the
/// `mux ls` table (`remote::mux_ls`) can tell "no endpoints" from a
/// listing without string-matching a copy of this text.
pub const MUX_LS_EMPTY: &str = "no mux endpoints\n";

/// The #156 soak instrument: one status line per endpoint socket under the
/// mux dir. See [`mux_ls_in`].
pub fn mux_ls() -> Result<String> {
    mux_ls_in(&mux_dir()?)
}

/// Enumerates `<dir>/*.sock` (sorted; non-`.sock` entries — pidfiles, logs
/// — are skipped) and probes each: a live daemon answers hello + `Status`
/// on the OBSERVER path (no ref taken, the linger clock untouched) and its
/// own one-liner is printed verbatim; a §6 stamp mismatch is labeled an
/// old-generation daemon rather than probed further; a socket nothing
/// answers on is flagged stale (a daemon that died without unlinking).
fn mux_ls_in(dir: &Path) -> Result<String> {
    let mut keys: Vec<String> = std::fs::read_dir(dir)
        .map_err(|e| util::Error::Msg(format!("mux dir {}: {e}", dir.display())))?
        .filter_map(|ent| {
            let name = ent.ok()?.file_name().into_string().ok()?;
            name.strip_suffix(".sock").map(str::to_string)
        })
        .collect();
    keys.sort();
    if keys.is_empty() {
        return Ok(MUX_LS_EMPTY.to_string());
    }
    let mut out = String::new();
    for key in keys {
        let sock = mux_socket_path_in(dir, &key);
        match probe_endpoint(&sock) {
            Ok(line) => {
                out.push_str(line.trim_end_matches('\n'));
                out.push_str(&ls_annotation(&sock));
            }
            Err(e) => out.push_str(&format!("mux {key}: stale ({e})")),
        }
        out.push('\n');
    }
    Ok(out)
}

/// `<key>.dest` beside `<key>.sock`: the `[user@]host` the daemon serves.
fn dest_sidecar(sock: &Path) -> PathBuf {
    sock.with_extension("dest")
}

/// `<key>.spellings` beside `<key>.sock`: every typed `[user@]host` that
/// led to this endpoint, one per line (posh#293), for `posh mux ls`.
/// Best-effort and bounded: a missing file only drops the annotation.
fn spellings_sidecar(sock: &Path) -> PathBuf {
    sock.with_extension("spellings")
}

/// Most spellings kept per endpoint — the file is read on every `mux ls`.
const MAX_SPELLINGS: usize = 16;

/// Record `dest` as a spelling of the endpoint at `sock`, once.
fn note_spelling(sock: &Path, dest: &str) {
    let path = spellings_sidecar(sock);
    let have = std::fs::read_to_string(&path).unwrap_or_default();
    let lines: Vec<&str> = have.lines().collect();
    if lines.contains(&dest) || lines.len() >= MAX_SPELLINGS {
        return;
    }
    use std::io::Write as _;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(f, "{dest}");
    }
}

/// The ` name=<canonical> spellings=<a>,<b>` tail a `mux ls` line carries
/// for an endpoint opened under a canonical key; empty for an old-key
/// endpoint (no sidecars), whose line is unchanged.
fn ls_annotation(sock: &Path) -> String {
    let spellings: Vec<String> = std::fs::read_to_string(spellings_sidecar(sock))
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.is_empty() && !l.contains(char::is_whitespace) && !l.contains('='))
        .map(str::to_string)
        .collect();
    if spellings.is_empty() {
        return String::new();
    }
    let name = std::fs::read_to_string(dest_sidecar(sock))
        .ok()
        .and_then(|d| endpoint_name::lookup_cached(d.trim()))
        .map(|c| format!(" name={}", c.display()))
        .unwrap_or_default();
    format!("{name} spellings={}", spellings.join(","))
}

/// FDR 0016: the destinations (`[user@]host`, as typed) of every LIVE mux
/// endpoint under the mux dir — the hosts the all-hosts session picker
/// lists. A socket nothing answers on, or one without its `.dest` sidecar
/// (a pre-FDR-0016 daemon), is skipped: the picker shows the connected set
/// it can name, never a stale one.
pub fn live_endpoint_dests() -> Result<Vec<String>> {
    live_endpoint_dests_in(&mux_dir()?)
}

fn live_endpoint_dests_in(dir: &Path) -> Result<Vec<String>> {
    let mut keys: Vec<String> = std::fs::read_dir(dir)
        .map_err(|e| util::Error::Msg(format!("mux dir {}: {e}", dir.display())))?
        .filter_map(|ent| {
            let name = ent.ok()?.file_name().into_string().ok()?;
            name.strip_suffix(".sock").map(str::to_string)
        })
        .collect();
    keys.sort();
    let mut dests = Vec::new();
    for key in keys {
        let sock = mux_socket_path_in(dir, &key);
        if probe_endpoint(&sock).is_err() {
            continue;
        }
        if let Ok(dest) = std::fs::read_to_string(dest_sidecar(&sock)) {
            let dest = dest.trim();
            if !dest.is_empty() {
                dests.push(dest.to_string());
            }
        }
    }
    Ok(dests)
}

/// The keys of every live endpoint serving `dest` (`[user@]host`), whatever
/// its family, port range or §6 variant — read from the `.dest` sidecars,
/// since the slug key is not reversible. The user must match and the host
/// matches case-folded, as [`dest_key`] folds it.
fn live_keys_for_dest(dir: &Path, dest: &str) -> Vec<String> {
    let (user, host) = split_dest(dest);
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut keys: Vec<String> = entries
        .filter_map(|ent| {
            let name = ent.ok()?.file_name().into_string().ok()?;
            name.strip_suffix(".sock").map(str::to_string)
        })
        .filter(|key| {
            let sock = mux_socket_path_in(dir, key);
            let Ok(served) = std::fs::read_to_string(dest_sidecar(&sock)) else {
                return false;
            };
            let served = served.trim();
            let (s_user, s_host) = split_dest(served);
            // Typed match first (no lookups); else the same canonical
            // identity (posh#293): another spelling of the same machine.
            let same = (s_user == user && s_host.eq_ignore_ascii_case(host))
                || match (
                    endpoint_name::lookup_cached(dest),
                    endpoint_name::lookup_cached(served),
                ) {
                    (Some(a), Some(b)) => a == b,
                    _ => false,
                };
            same && UnixStream::connect(&sock).is_ok()
        })
        .collect();
    keys.sort();
    keys
}

/// RFC 0013 §4 tuning lever: per-endpoint bound on a status-socket read. A
/// live peer answers over a unix socket in microseconds; 200 ms flags a
/// wedged one as stale without stalling the listing. Revisit against real
/// contention (the design doc's change signal).
const ENDPOINT_STATUS_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(200);

/// What [`endpoint_status_ls`] returns when no status sockets exist —
/// exported like [`MUX_LS_EMPTY`] so the `mux ls` table can skip it
/// without string-matching a copy.
pub const ENDPOINT_LS_EMPTY: &str = "no remote endpoints\n";

/// RFC 0013 §4 — the SERVER-host counterpart of [`mux_ls`]: one line per
/// mux-peer status socket under this host's `agent/` dir (the endpoints
/// serving OTHER client hosts' agents into this machine), each read
/// connect → EOF. Answers "is the endpoint from host X alive, and how
/// stale" locally, without touching the wire. The `served` rows of the
/// `mux ls` table and the second half of `mux ls --raw`.
pub fn endpoint_status_ls() -> Result<String> {
    endpoint_status_ls_in(&crate::session::socket_base_from_env().join("agent"))
}

/// The enumeration behind [`endpoint_status_ls`], pure-path so tests drive
/// it against a temp dir. A missing dir is "no endpoints", not an error.
fn endpoint_status_ls_in(dir: &Path) -> Result<String> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Ok(ENDPOINT_LS_EMPTY.to_string());
    };
    let mut names: Vec<String> = rd
        .filter_map(|ent| {
            let name = ent.ok()?.file_name().into_string().ok()?;
            name.strip_suffix(".status.sock").map(str::to_string)
        })
        .collect();
    names.sort();
    if names.is_empty() {
        return Ok(ENDPOINT_LS_EMPTY.to_string());
    }
    let mut out = String::new();
    for name in names {
        match read_endpoint_status(&dir.join(format!("{name}.status.sock"))) {
            Ok(line) => out.push_str(&format!("endpoint {name}: {}", line.trim_end())),
            Err(e) => out.push_str(&format!("endpoint {name}: stale ({e})")),
        }
        out.push('\n');
    }
    Ok(out)
}

/// connect → read-to-EOF against one status socket, bounded by
/// [`ENDPOINT_STATUS_TIMEOUT`]. An empty reply is an error (the peer
/// accepted but said nothing — wedged, not merely slow).
fn read_endpoint_status(path: &Path) -> Result<String> {
    use std::io::Read as _;
    let mut s = UnixStream::connect(path)?;
    s.set_read_timeout(Some(ENDPOINT_STATUS_TIMEOUT))?;
    let mut line = String::new();
    s.read_to_string(&mut line)?;
    if line.is_empty() {
        return Err(util::Error::from("empty status reply"));
    }
    Ok(line)
}

/// Hello + `Status` against one endpoint socket, bounded by
/// [`LS_STATUS_TIMEOUT`]; returns the daemon's own status one-liner.
fn probe_endpoint(path: &Path) -> Result<String> {
    use std::io::Write;
    let mut s = UnixStream::connect(path)?;
    let (mut buf, ack) = hello_handshake(&mut s, LS_STATUS_TIMEOUT)?;
    if ack.stamp != MUX_PROTO_STAMP {
        return Ok(format!(
            "mux {}: old-generation daemon (stamp {}, ours {})",
            ack.key, ack.stamp, MUX_PROTO_STAMP
        ));
    }
    s.write_all(&encode_mux_frame(MuxTag::Status, b""))?;
    let frame = await_frame(&mut s, &mut buf, LS_STATUS_TIMEOUT, MuxTag::StatusReply)?;
    Ok(String::from_utf8_lossy(&frame.payload).into_owned())
}

/// The invocation-seam gate (M1 Task 4.3): decides who owns agent
/// forwarding for a remote invocation. Off, or with forwarding already
/// resolved off, it is a pass-through — the construction sites see exactly
/// what FDR 0004 resolution produced and no endpoint is touched. On, with a
/// resolved source, `ensure` runs BEFORE the session bootstrap: success
/// moves ownership to the endpoint (session `agent_source` becomes `None`,
/// so `remote_command` carries no `-A` and no per-session `srv-<pid>`
/// endpoint exists) and the returned handle must be held for the
/// invocation's lifetime; ANY failure warns once and falls back to
/// per-connection forwarding exactly as today — never strand the user
/// agentless.
pub fn apply_mux_gate(
    selected: bool,
    agent_source: Option<PathBuf>,
    ensure: impl FnOnce(&Path) -> Result<MuxHandle>,
) -> (Option<PathBuf>, Option<MuxHandle>) {
    if !selected {
        return (agent_source, None);
    }
    let Some(source) = agent_source else {
        // Forwarding resolved off: nothing for the endpoint to OWN, so no
        // spawn at all. An endpoint can now be session-only (see
        // [`EndpointRequest::agent_source`]) — but this gate is reached only
        // on the per-invocation fallback, where the attach is NOT riding the
        // endpoint. An endpoint ensured here would carry no session and have
        // no agent to serve: an ssh bootstrap, a double fork and an idle UDP
        // connection bought for nothing. The M2 path is where a
        // forwarding-off attach gets its endpoint, and it ensures one
        // directly. Keeping this early return also keeps the POSH_MUX=0
        // rollback's bootstrap bytes identical for forwarding-off
        // invocations.
        return (None, None);
    };
    match ensure(&source) {
        Ok(handle) => {
            util::log_write(
                "info",
                &format!(
                    "mux endpoint {} {}; session forwarding off",
                    handle.key(),
                    handle.state().label()
                ),
            );
            (None, Some(handle))
        }
        Err(e) => {
            eprintln!(
                "posh: mux endpoint unavailable ({e}); falling back to per-connection agent forwarding"
            );
            (Some(source), None)
        }
    }
}

/// Sends the invocation's `MuxSessionRef` and BLOCKS (bounded, the hello
/// machinery) for the daemon's `RefAck` before wrapping the connection: only
/// a confirmed ref lets the caller surrender per-connection forwarding — a
/// daemon that dies, hangs, or closes pre-ack is an `Err`, which
/// [`apply_mux_gate`]'s fallback turns back into per-connection forwarding.
/// From the ack on, the open socket IS the ref.
fn claim_ref(
    mut stream: UnixStream,
    mut buf: MuxFrameBuffer,
    ack: MuxHelloAck,
    timeout: std::time::Duration,
) -> Result<MuxHandle> {
    use std::io::Write;
    stream.write_all(&encode_mux_frame(MuxTag::SessionRef, b""))?;
    await_frame(&mut stream, &mut buf, timeout, MuxTag::RefAck)?;
    Ok(MuxHandle {
        conn: stream,
        buf,
        state: ack.state,
        key: ack.key,
        endpoint_source: ack.source,
    })
}

/// The one-line warning an invocation gets when the endpoint it just joined
/// does not forward the agent it resolved. The endpoint keeps ITS source
/// either way — a daemon inherited its spawner's resolution and only a
/// restart changes it — so this reports divergence rather than repairing it.
///
/// Two shapes diverge, and only two. A DIFFERENT source is the FDR 0014
/// Finding-3 case. A session-only endpoint (`None`) where this invocation
/// resolved an agent is the newer one, reachable whenever a forwarding-off
/// attach spawned the endpoint first: agent forwarding is simply absent
/// here, and saying so beats letting the user discover it at the first
/// `git push`. The reverse — an agent endpoint joined by an invocation that
/// wants no forwarding — is NOT a warning: that invocation asked for
/// nothing and loses nothing, and warning would fire on the ordinary mix of
/// forwarding and `--no-forward-agent` attaches to one host.
fn source_warning(key: &str, endpoint: Option<&Path>, local: Option<&Path>) -> Option<String> {
    match (endpoint, local) {
        (Some(theirs), Some(ours)) if theirs != ours => Some(format!(
            "posh: mux endpoint {key} forwards {}; restart it to change (this \
             invocation resolved {})",
            theirs.display(),
            ours.display()
        )),
        (None, Some(ours)) => Some(format!(
            "posh: mux endpoint {key} carries sessions only and forwards no \
             agent; restart it to forward {}",
            ours.display()
        )),
        _ => None,
    }
}

/// Whether a session bootstrapped alongside `handle` should be asked to
/// export `<base>/agent/sock` into its shell (posh#161,
/// `SshOptions::agent_export`). True only when an endpoint exists AND it
/// forwards an agent: pointing a session at a session-only endpoint's
/// socket would hand its shell an `SSH_AUTH_SOCK` whose every request is
/// answered FAIL — a silent agent breakage that looks like a hung agent,
/// not like forwarding being off.
pub fn session_agent_export(handle: Option<&MuxHandle>) -> bool {
    handle.is_some_and(MuxHandle::forwards_agent)
}

/// The local hostname via gethostname(2); `"unknown"` when the call fails or
/// reports an empty name, so [`client_id`] never yields an empty id. Also
/// the host half of a local attach's default title (`picker::default_title`).
pub(crate) fn hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: gethostname writes at most buf.len() bytes into a valid,
    // exclusively held buffer; no pointers escape the call.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len()) };
    if rc != 0 {
        return "unknown".to_string();
    }
    // POSIX leaves NUL-termination unspecified on truncation; force one so
    // the scan below is bounded either way.
    buf[buf.len() - 1] = 0;
    let end = buf.iter().position(|&b| b == 0).unwrap_or(0);
    let name = String::from_utf8_lossy(&buf[..end]);
    if name.is_empty() {
        "unknown".to_string()
    } else {
        name.into_owned()
    }
}

/// FDR 0023's end-to-end tests: the real daemon loop and the real remote
/// peer loop over loopback UDP, with TCP on both sides.
#[cfg(test)]
mod forward_e2e;

#[cfg(test)]
mod tests {
    use super::*;

    // --- MuxState: the refcount/linger machine (M1 Task 3.1), virtual time ---

    #[test]
    fn refs_gate_serviceability_exactly() {
        let mut st = MuxState::new(60_000, 0);
        assert!(!st.serviceable(), "no refs at spawn: agent service off");
        st.add_ref();
        assert!(st.serviceable(), "first ref turns agent service on");
        st.add_ref();
        assert!(st.serviceable());
        st.unref(10);
        assert!(st.serviceable(), "one of two refs dropped: still serviceable");
        st.unref(20);
        assert!(!st.serviceable(), "last ref dropped: service off at once");
        st.add_ref();
        assert!(st.serviceable(), "re-ref re-enables");
    }

    #[test]
    fn unref_to_zero_starts_linger_and_expiry_signals_shutdown() {
        let mut st = MuxState::new(60_000, 0);
        st.add_ref();
        assert!(!st.should_exit(u64::MAX), "a held ref never expires");
        assert_eq!(st.next_deadline(), None, "no linger clock while referenced");
        st.unref(1_000);
        assert_eq!(st.next_deadline(), Some(61_000));
        assert!(!st.should_exit(60_999), "inside the linger window");
        assert!(st.should_exit(61_000), "linger expiry is the shutdown signal");
    }

    #[test]
    fn re_ref_during_linger_cancels_it() {
        let mut st = MuxState::new(60_000, 0);
        st.add_ref();
        st.unref(1_000);
        assert!(st.lingering());
        st.add_ref();
        assert!(!st.lingering(), "a fresh ref cancels the linger clock");
        assert!(!st.should_exit(u64::MAX));
        // The next unref restarts the window from ITS moment, not the old one.
        st.unref(500_000);
        assert!(!st.should_exit(559_999));
        assert!(st.should_exit(560_000));
    }

    #[test]
    fn zero_linger_exits_immediately_on_unref_but_not_before_spawn_grace() {
        let mut st = MuxState::new(0, 7);
        // POSH_MUX_PERSIST=0 must not exit the daemon before its spawner's
        // first ref can land: construction arms the spawn grace, and the
        // zero linger governs only the post-unref window.
        assert!(!st.should_exit(7), "the spawn grace outlives a zero linger");
        assert!(!st.should_exit(7 + SPAWN_GRACE_MS - 1));
        assert!(st.should_exit(7 + SPAWN_GRACE_MS), "an orphan still exits");
        st.add_ref();
        assert!(!st.should_exit(u64::MAX));
        st.unref(42);
        assert!(st.should_exit(42), "POSH_MUX_PERSIST=0: no linger after unref");
    }

    #[test]
    fn spawn_starts_an_orphan_linger_clock() {
        // A daemon whose spawner dies before ever connecting must not idle
        // forever: the linger clock is armed from construction, and the first
        // ref (the spawner's, in the normal path) cancels it.
        let st = MuxState::new(60_000, 100);
        assert!(!st.should_exit(60_099));
        assert!(st.should_exit(60_100));
    }

    #[test]
    fn ref_unref_cycles_track_refs() {
        let mut st = MuxState::new(60_000, 0);
        for round in 0..3u64 {
            st.add_ref();
            st.add_ref();
            st.unref(round);
            st.unref(round);
            assert!(!st.serviceable());
            assert!(st.lingering(), "round {round}: linger armed after each cycle");
        }
        // Unref below zero saturates rather than wrapping.
        st.unref(99);
        assert_eq!(st.refs(), 0);
    }

    // --- The keep (FDR 0014, posh#273): a serviceable standing connection ---

    #[test]
    fn a_keep_serves_with_no_ref_and_holds_off_the_linger() {
        let mut st = MuxState::new(60_000, 0);
        assert_eq!(st.set_keep(1_000_000, 0, 7), 1_000_007, "the wall-clock end");
        assert!(st.serviceable(), "a keep serves with no window open");
        assert!(!st.lingering(), "a keep cancels the orphan/linger clock");
        assert!(!st.should_exit(u64::MAX), "a kept endpoint never lingers out");
        assert_eq!(st.keep_until(), Some(1_000_007));
        // A window that opens and closes under a keep leaves service on.
        st.add_ref();
        st.unref(500);
        assert!(st.serviceable(), "the last ref dropping does not end a keep");
        assert!(!st.lingering());
        // Ending it is the unref-to-zero edge when no window is open.
        assert!(st.end_keep(2_000), "a keep was set");
        assert!(!st.serviceable());
        assert_eq!(st.next_deadline(), Some(62_000), "the linger starts when the keep ends");
        assert!(!st.end_keep(3_000), "nothing left to end");
    }

    #[test]
    fn ending_a_keep_with_a_window_open_keeps_service_and_no_linger() {
        let mut st = MuxState::new(60_000, 0);
        st.add_ref();
        st.set_keep(9_000, 0, 0);
        st.end_keep(100);
        assert!(st.serviceable(), "the window still serves");
        assert!(!st.lingering());
    }

    #[test]
    fn a_keep_is_due_at_its_end_by_either_clock_and_a_new_keep_replaces_it() {
        let mut st = MuxState::new(60_000, 0);
        assert!(!st.keep_due(u64::MAX, u64::MAX), "no keep, nothing due");
        // Monotonic now 100, wall now 1_000: a 10 s keep.
        st.set_keep(10_000, 100, 1_000);
        assert!(!st.keep_due(10_099, 10_999));
        assert!(st.keep_due(10_099, 11_000), "the wall clock ran on (the host slept)");
        assert!(st.keep_due(10_100, 0), "the wall clock was stepped back");
        st.set_keep(5_000, 100, 1_000);
        assert_eq!(st.keep_until(), Some(6_000), "a shorter keep replaces a longer one");
        assert!(st.keep_due(5_100, 1_000));
        st.end_keep(0);
        assert!(!st.keep_due(u64::MAX, u64::MAX), "an ended keep is not due");
    }

    #[test]
    fn keep_durations_need_a_unit_and_stay_within_seven_days() {
        assert_eq!(parse_keep_duration("90s"), Ok(90_000));
        assert_eq!(parse_keep_duration("90m"), Ok(5_400_000));
        assert_eq!(parse_keep_duration("8h"), Ok(28_800_000));
        assert_eq!(parse_keep_duration("1h30m"), Ok(5_400_000));
        assert_eq!(parse_keep_duration("7d"), Ok(604_800_000));
        for bad in ["", "90", "h", "8x", "1h30", "0m", "-1h", "8d", "800h", "1.5h"] {
            assert!(parse_keep_duration(bad).is_err(), "{bad:?} must be refused");
        }
        assert_eq!(DEFAULT_KEEP_MS, 28_800_000, "the operator's default: 8h");
    }

    #[test]
    fn keep_request_and_ack_round_trip() {
        let req = KeepRequest { duration_ms: 28_800_000 };
        assert_eq!(KeepRequest::decode(&req.encode()), Some(req));
        assert_eq!(KeepRequest::decode(&[1, 2, 3]), None, "short payload");
        for ack in [
            KeepAck::Kept { until_ms: 1_798_000_000_000 },
            KeepAck::Ended { was_kept: true },
            KeepAck::Ended { was_kept: false },
            KeepAck::Refused { text: "this endpoint forwards no agent".into() },
        ] {
            assert_eq!(KeepAck::decode(&ack.encode()), Some(ack.clone()), "{ack:?}");
        }
        assert_eq!(KeepAck::decode(&[]), None);
        assert_eq!(KeepAck::decode(&[9]), None, "unknown kind");
    }

    // --- The mux IPC protocol (M1 Task 3.2): codecs + conn lifecycle ---

    #[test]
    fn mux_stamp_pins_rfc0011_envelope_ver() {
        // The compile-time stamp is "<mux IPC generation>/" + the RFC 0011 §2
        // envelope version this build speaks; bumping VER_1 without bumping
        // the stamp (or vice versa) must fail here, since §6 keys endpoint
        // compatibility on it. The generation is "mux2" since the hello ack's
        // source became optional (a session-only endpoint); the envelope
        // version it pins is unchanged.
        assert_eq!(
            MUX_PROTO_STAMP,
            format!("mux2/{}", crate::remote::channel::VER_1)
        );
    }

    #[test]
    fn mux_hello_roundtrips_and_rejects_truncation() {
        let hello = MuxHello {
            pid: 4242,
            stamp: MUX_PROTO_STAMP.to_string(),
        };
        assert_eq!(MuxHello::decode(&hello.encode()), Some(hello));
        // An empty stamp survives (it just mismatches later).
        let bare = MuxHello {
            pid: 1,
            stamp: String::new(),
        };
        assert_eq!(MuxHello::decode(&bare.encode()), Some(bare));
        assert_eq!(MuxHello::decode(b""), None);
        assert_eq!(MuxHello::decode(&[0u8; 3]), None);
    }

    #[test]
    fn mux_hello_ack_roundtrips_all_states_and_rejects_truncation() {
        for state in [
            MuxConnState::Bootstrapping,
            MuxConnState::Connected,
            MuxConnState::Draining,
            MuxConnState::Reconnecting,
        ] {
            let ack = MuxHelloAck {
                state,
                stamp: MUX_PROTO_STAMP.to_string(),
                key: "example.com-4".to_string(),
                source: Some(PathBuf::from("/run/user/1000/agent.sock")),
            };
            assert_eq!(MuxHelloAck::decode(&ack.encode()), Some(ack));
        }
        // A session-only endpoint reports no source at all: the trailing
        // field goes empty on the wire and decodes back to None, never to an
        // empty path (an empty path is not a legitimate agent socket).
        let bare = MuxHelloAck {
            state: MuxConnState::Connected,
            stamp: "s".into(),
            key: "k".into(),
            source: None,
        };
        let wire = bare.encode();
        assert_eq!(MuxHelloAck::decode(&wire), Some(bare));
        assert_eq!(
            MuxHelloAck::decode(&wire).unwrap().source,
            None,
            "an empty tail is the session-only endpoint, not PathBuf::new()"
        );
        assert_eq!(MuxHelloAck::decode(b""), None);
        assert_eq!(MuxHelloAck::decode(&[1u8, 9, 0]), None, "stamp_len past end");
        // key_len reaching past the payload end is rejected too.
        let mut truncated = MuxHelloAck {
            state: MuxConnState::Connected,
            stamp: "s".into(),
            key: "key".into(),
            source: None,
        }
        .encode();
        truncated.truncate(truncated.len() - 2); // cut into the key
        assert_eq!(MuxHelloAck::decode(&truncated), None, "key_len past end");
        // Unknown state byte is rejected, not guessed.
        let mut wire = MuxHelloAck {
            state: MuxConnState::Connected,
            stamp: "s".into(),
            key: "k".into(),
            source: Some(PathBuf::from("/a")),
        }
        .encode();
        wire[0] = 9;
        assert_eq!(MuxHelloAck::decode(&wire), None);
    }

    // The OPEN-body resume codec's round-trip + skew tolerance (bare-target
    // INITIAL, the versioned cursor, the legacy frame-only tail) is tested in
    // `crate::remote::resume` — the cursor lives with its wire form now.

    #[test]
    fn session_open_ack_roundtrips_ok_and_failure() {
        let ok = MuxSessionOpenAck::Granted { ordinal: 0x1122_3344_5566 };
        assert_eq!(MuxSessionOpenAck::decode(&ok.encode()), Some(ok.clone()));
        let no = MuxSessionOpenAck::Refused { reason: "table full".into() };
        assert_eq!(MuxSessionOpenAck::decode(&no.encode()), Some(no));
        // Truncated grant and unknown flag byte both reject.
        assert_eq!(MuxSessionOpenAck::decode(&[1, 0, 0]), None);
        assert_eq!(MuxSessionOpenAck::decode(&[9]), None);
        assert_eq!(MuxSessionOpenAck::decode(&[]), None);
    }

    #[test]
    fn session_frame_prefixes_srtt_and_keeps_body_opaque() {
        let body = b"\x00opaque server frame bytes\xff";
        let wire = encode_session_frame(137, body);
        let (srtt, out) = decode_session_frame(&wire).unwrap();
        assert_eq!(srtt, 137);
        assert_eq!(out, body);
        // A frame near the M1 4 KiB bound (raised for M2) survives framing.
        let big = vec![0xEEu8; 64 * 1024];
        let framed = encode_mux_frame(MuxTag::SessionFrame, &encode_session_frame(9, &big));
        let mut buf = MuxFrameBuffer::default();
        buf.feed(&framed);
        let f = buf.next().unwrap().unwrap();
        assert_eq!(f.tag, MuxTag::SessionFrame);
        assert_eq!(decode_session_frame(&f.payload).unwrap().1.len(), big.len());
        // Truncation rejects.
        assert_eq!(decode_session_frame(&[1, 2]), None);
    }

    #[test]
    fn session_close_roundtrips_both_origins() {
        let local = MuxSessionClose { remote: false, payload: Vec::new() };
        assert_eq!(MuxSessionClose::decode(&local.encode()), Some(local));
        let remote = MuxSessionClose { remote: true, payload: b"exit 3".to_vec() };
        assert_eq!(MuxSessionClose::decode(&remote.encode()), Some(remote));
        assert_eq!(MuxSessionClose::decode(&[]), None);
        assert_eq!(MuxSessionClose::decode(&[7]), None, "unknown origin rejects");
    }

    #[test]
    fn session_tags_roundtrip_through_the_frame_buffer() {
        // SessionOpen's payload is the bare UTF-8 target; SessionMsg is
        // opaque bytes — both ride the zmx framing unchanged, and an
        // UNKNOWN tag between them is skipped (forward compatibility).
        let mut buf = MuxFrameBuffer::default();
        buf.feed(&encode_mux_frame(MuxTag::SessionOpen, b"box:dev"));
        buf.feed(&[42, 3, 0, 0, 0, 1, 2, 3]); // unknown tag 42, skipped
        buf.feed(&encode_mux_frame(MuxTag::SessionMsg, b"\x01client message"));
        let open = buf.next().unwrap().unwrap();
        assert_eq!(open.tag, MuxTag::SessionOpen);
        assert_eq!(open.payload, b"box:dev");
        let msg = buf.next().unwrap().unwrap();
        assert_eq!(msg.tag, MuxTag::SessionMsg);
        assert_eq!(msg.payload, b"\x01client message");
        assert!(buf.next().unwrap().is_none());
    }

    #[test]
    fn mux_frame_buffer_reassembles_split_frames_and_skips_unknown_tags() {
        let mut wire = encode_mux_frame(MuxTag::Hello, b"abc");
        wire.extend_from_slice(&[0xee, 2, 0, 0, 0, b'x', b'y']); // unknown tag
        wire.extend_from_slice(&encode_mux_frame(MuxTag::SessionRef, b""));
        let mut buf = MuxFrameBuffer::default();
        // Byte-at-a-time delivery (ADR-0003): frames appear only when complete.
        for (i, b) in wire.iter().enumerate() {
            buf.feed(&[*b]);
            if i + 1 < encode_mux_frame(MuxTag::Hello, b"abc").len() {
                assert_eq!(buf.next().unwrap(), None);
            }
        }
        let first = buf.next().unwrap().unwrap();
        assert_eq!(first.tag, MuxTag::Hello);
        assert_eq!(first.payload, b"abc");
        let second = buf.next().unwrap().unwrap();
        assert_eq!(second.tag, MuxTag::SessionRef, "unknown tag skipped");
        assert!(second.payload.is_empty());
        assert_eq!(buf.next().unwrap(), None);
    }

    #[test]
    fn mux_frame_rejects_oversize_length() {
        let mut wire = vec![MuxTag::Hello as u8];
        wire.extend_from_slice(&u32::MAX.to_le_bytes());
        let mut buf = MuxFrameBuffer::default();
        buf.feed(&wire);
        assert!(buf.next().is_err(), "a hostile length must not drive buffering");
    }

    /// A connected daemon-side conn + the client end of the socketpair.
    fn ipc_pair() -> (IpcConn, std::os::unix::net::UnixStream) {
        let (daemon_side, client_side) = std::os::unix::net::UnixStream::pair().unwrap();
        daemon_side.set_nonblocking(true).unwrap();
        (IpcConn::with_id(daemon_side, 0), client_side)
    }

    /// The agent-source path every `test_ctx` daemon reports in its ack.
    const TEST_CTX_SOURCE: &str = "/run/user/1000/test-agent.sock";

    fn test_ctx(key: &str) -> MuxStatusCtx<'_> {
        MuxStatusCtx {
            key,
            conn_state: MuxConnState::Connected,
            peer: None,
            heard_age_ms: 12,
            channels: 0,
            agent_source: Some(Path::new(TEST_CTX_SOURCE)),
            congestion: (262_144, 0, 0),
            remote_ident: None,
            session_channels: 0,
            forwards: 0,
            forward_stats: forward::ForwardStats::default(),
        }
    }

    /// Reads one mux frame off a blocking client-side stream.
    fn read_client_frame(stream: &mut std::os::unix::net::UnixStream) -> MuxFrame {
        use std::io::Read;
        let mut buf = MuxFrameBuffer::default();
        loop {
            if let Some(f) = buf.next().unwrap() {
                return f;
            }
            let mut tmp = [0u8; 256];
            let n = stream.read(&mut tmp).unwrap();
            assert!(n > 0, "conn closed before a frame arrived");
            buf.feed(&tmp[..n]);
        }
    }

    #[test]
    fn ipc_hello_ref_status_drop_lifecycle_over_socketpair() {
        use std::io::Write;
        let (mut conn, mut client) = ipc_pair();
        let mut state = MuxState::new(60_000, 0);
        let ctx = test_ctx("example.com-4");

        // Hello -> HelloAck carrying our stamp, connection state, and key.
        let hello = MuxHello {
            pid: 7,
            stamp: MUX_PROTO_STAMP.to_string(),
        };
        client
            .write_all(&encode_mux_frame(MuxTag::Hello, &hello.encode()))
            .unwrap();
        assert!(process_ipc_conn(&mut conn, &mut state, &ctx, &mut Vec::new()));
        let ack_frame = read_client_frame(&mut client);
        assert_eq!(ack_frame.tag, MuxTag::HelloAck);
        let ack = MuxHelloAck::decode(&ack_frame.payload).unwrap();
        assert_eq!(ack.stamp, MUX_PROTO_STAMP);
        assert_eq!(ack.state, MuxConnState::Connected);
        assert_eq!(ack.key, "example.com-4");
        assert_eq!(
            ack.source.as_deref(),
            Some(Path::new(TEST_CTX_SOURCE)),
            "the ack reports the daemon's resolved agent source"
        );
        assert!(!state.serviceable(), "hello alone holds no ref");

        // SessionRef -> serviceable, confirmed by a RefAck. One exchange per
        // step (read_client_frame buffers per call, so coalesced replies
        // would be lost across calls).
        client
            .write_all(&encode_mux_frame(MuxTag::SessionRef, b""))
            .unwrap();
        assert!(process_ipc_conn(&mut conn, &mut state, &ctx, &mut Vec::new()));
        assert_eq!(state.refs(), 1);
        assert!(state.serviceable());
        assert_eq!(read_client_frame(&mut client).tag, MuxTag::RefAck);
        // A duplicate on the same conn stays one ref — and is RE-acked, so a
        // waiting client can never hang on an idempotent ref.
        client
            .write_all(&encode_mux_frame(MuxTag::SessionRef, b""))
            .unwrap();
        assert!(process_ipc_conn(&mut conn, &mut state, &ctx, &mut Vec::new()));
        assert_eq!(state.refs(), 1, "one accepted conn = at most one ref");
        assert_eq!(
            read_client_frame(&mut client).tag,
            MuxTag::RefAck,
            "a duplicate SessionRef is re-acked"
        );

        // Status -> a one-line summary with the live counters.
        client
            .write_all(&encode_mux_frame(MuxTag::Status, b""))
            .unwrap();
        assert!(process_ipc_conn(&mut conn, &mut state, &ctx, &mut Vec::new()));
        let status_frame = read_client_frame(&mut client);
        assert_eq!(status_frame.tag, MuxTag::StatusReply);
        let line = String::from_utf8(status_frame.payload).unwrap();
        assert!(!line.contains('\n'), "one line: {line:?}");
        for needle in [
            "example.com-4",
            // The daemon's OWN build: a long-lived daemon answers with the
            // code it runs, not what's on disk — the "is this daemon stale"
            // introspection question.
            concat!("self=", env!("POSH_BUILD")),
            "refs=1",
            "channels=0",
            "session_channels=0",
            "heard=12ms",
            "cwnd=262144",
            "cuts=0",
            "streak_hwm=0",
        ] {
            assert!(line.contains(needle), "{needle:?} missing from {line:?}");
        }
        // A reconnecting ctx renders its state truthfully (posh#162: the
        // status must stop claiming `connected` on a dead wire).
        let mut reconnecting = test_ctx("example.com-4");
        reconnecting.conn_state = MuxConnState::Reconnecting;
        assert!(
            status_line(&reconnecting, &state).contains("state=reconnecting"),
            "the Reconnecting label must reach the status line"
        );

        // Dropping the IPC connection auto-unrefs (crashed client safety).
        drop(client);
        assert!(!process_ipc_conn(&mut conn, &mut state, &ctx, &mut Vec::new()), "EOF ends the conn");
        drop_ipc_conn(&conn, &mut state, 5_000);
        assert_eq!(state.refs(), 0);
        assert!(!state.serviceable());
        assert!(state.lingering(), "auto-unref-to-zero arms the linger clock");
    }

    #[test]
    fn ipc_mismatched_hello_stamp_is_answered_then_rejected() {
        use std::io::Write;
        let (mut conn, mut client) = ipc_pair();
        let mut state = MuxState::new(60_000, 0);
        state.add_ref(); // an unrelated live ref must survive the rejection
        let ctx = test_ctx("k");
        let hello = MuxHello {
            pid: 9,
            stamp: "mux0/9".to_string(),
        };
        client
            .write_all(&encode_mux_frame(MuxTag::Hello, &hello.encode()))
            .unwrap();
        // §6: never negotiate down — answer with OUR stamp (so the client can
        // tell and start a fresh endpoint), then reject the connection.
        assert!(!process_ipc_conn(&mut conn, &mut state, &ctx, &mut Vec::new()));
        let ack = MuxHelloAck::decode(&read_client_frame(&mut client).payload).unwrap();
        assert_eq!(ack.stamp, MUX_PROTO_STAMP);
        assert!(!conn.holds_ref);
        drop_ipc_conn(&conn, &mut state, 0);
        assert_eq!(state.refs(), 1, "rejection must not touch other refs");
    }

    #[test]
    fn ipc_session_ref_before_hello_is_a_protocol_error() {
        use std::io::Write;
        let (mut conn, mut client) = ipc_pair();
        let mut state = MuxState::new(60_000, 0);
        let ctx = test_ctx("k");
        client
            .write_all(&encode_mux_frame(MuxTag::SessionRef, b""))
            .unwrap();
        assert!(!process_ipc_conn(&mut conn, &mut state, &ctx, &mut Vec::new()));
        assert_eq!(state.refs(), 0);
    }

    // --- The daemon (M1 Task 3.3): bind seam + the loop over loopback ---

    #[test]
    fn losing_bind_race_connects_to_the_live_winner() {
        let base = temp_base();
        let path = base.join("race.sock");
        let winner = match bind_or_probe(&path).unwrap() {
            MuxBind::Bound(l) => l,
            MuxBind::ExistingDaemon => panic!("first bind must win"),
        };
        // A second binder while the winner LIVES: detect it and defer — the
        // spawner then talks to the winner instead of spawning a duplicate.
        match bind_or_probe(&path).unwrap() {
            MuxBind::ExistingDaemon => {}
            MuxBind::Bound(_) => panic!("must not steal a live daemon's socket"),
        }
        drop(winner);
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn stale_mux_socket_is_unlinked_and_rebound() {
        let base = temp_base();
        let path = base.join("stale.sock");
        // A crashed daemon leaves the socket file behind with nothing
        // accepting: connect fails, so the next spawner reclaims it.
        match bind_or_probe(&path).unwrap() {
            MuxBind::Bound(l) => drop(l), // dead, file still present
            MuxBind::ExistingDaemon => panic!("first bind must win"),
        }
        assert!(std::fs::symlink_metadata(&path).is_ok(), "stale file remains");
        match bind_or_probe(&path).unwrap() {
            MuxBind::Bound(_) => {}
            MuxBind::ExistingDaemon => panic!("a dead socket must be reclaimed"),
        }
        std::fs::remove_dir_all(&base).ok();
    }

    /// End-to-end daemon-loop lifecycle against a synthetic remote — the
    /// Task 2 [`agent_only_loop`](crate::remote::server) on loopback UDP is
    /// the ideal peer. Drives: hello/ack over the real IPC socket, the
    /// FDR 0014 M1 serviceability gate (an agent consumer is FAILed while
    /// refs == 0, serviced after `MuxSessionRef`), `MuxStatus` through the
    /// loop, and auto-unref-on-close arming the linger that exits the loop.
    #[test]
    fn mux_loop_gates_agent_service_on_refs_and_exits_after_linger() {
        use std::io::{Read, Write};
        use std::os::unix::net::{UnixListener, UnixStream};

        const REQUEST: &[u8] = b"AGENT-REQUEST-PING";
        const REPLY: &[u8] = b"AGENT-REPLY-PONG";

        let local_base = temp_base();
        let remote_base = temp_base();
        let agent_sock = local_base.join("fake-agent.sock");

        // Fake local ssh-agent: exactly one connection is ever expected to
        // reach it — the serviceable phase-2 round-trip. The FAILed phase-1
        // attempt must never dial it.
        let agent_listener = UnixListener::bind(&agent_sock).unwrap();
        let agent_thread = std::thread::spawn(move || {
            if let Ok((mut s, _)) = agent_listener.accept() {
                let mut buf = vec![0u8; REQUEST.len()];
                if s.read_exact(&mut buf).is_ok() {
                    assert_eq!(buf, REQUEST);
                    let _ = s.write_all(REPLY);
                }
            }
        });

        // The synthetic remote: a real agent-only server (Task 2) with a
        // short peer timeout so it exits once the daemon goes silent.
        let key = crate::remote::crypto::Key::random();
        let (server_conn, port) =
            Connection::server((63400, 63449), &key, Family::Inet).unwrap();
        let endpoint =
            crate::remote::agent::AgentEndpoint::new_mux(&remote_base, "muxdaemon").unwrap();
        let well_known = endpoint.sock_path().to_path_buf();
        let remote = std::thread::spawn(move || {
            crate::remote::server::agent_only_loop(server_conn, endpoint, 4_000)
        });

        // The daemon loop under test, on its own thread: real IPC listener,
        // real loopback connection, a 3 s linger — the same clock also arms
        // at construction (the orphan guard), so it must outlast the
        // pre-ref phase-1 exchange below.
        let sock_path = local_base.join("dest.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let addr = format!("127.0.0.1:{port}").parse().unwrap();
        let conn = Connection::client(addr, &key).unwrap();
        let daemon = {
            let agent_sock = agent_sock.clone();
            std::thread::spawn(move || {
                mux_loop(
                    listener,
                    conn,
                    Some(&agent_sock),
                    3_000,
                    "test-dest",
                    &mut || panic!("this test never reconnects"),
                    WireLiveness::default(),
                )
            })
        };

        // IPC hello.
        let mut ipc = UnixStream::connect(&sock_path).unwrap();
        ipc.set_read_timeout(Some(std::time::Duration::from_secs(8)))
            .unwrap();
        let hello = MuxHello {
            pid: std::process::id(),
            stamp: MUX_PROTO_STAMP.to_string(),
        };
        ipc.write_all(&encode_mux_frame(MuxTag::Hello, &hello.encode()))
            .unwrap();
        let ack = MuxHelloAck::decode(&read_client_frame(&mut ipc).payload).unwrap();
        assert_eq!(ack.state, MuxConnState::Connected);
        assert_eq!(ack.stamp, MUX_PROTO_STAMP);
        assert_eq!(ack.key, "test-dest");
        assert_eq!(
            ack.source.as_deref(),
            Some(agent_sock.as_path()),
            "the loop reports its agent source"
        );

        // Phase 1 — refs == 0 (the FDR 0014 M1 policy): a consumer on the
        // remote's agent/sock is answered with FAIL, never the local agent.
        let mut refused = UnixStream::connect(&well_known).unwrap();
        refused
            .set_read_timeout(Some(std::time::Duration::from_secs(8)))
            .unwrap();
        // The FAIL can close the socket before this write lands (EPIPE) —
        // that is refusal evidence too, so the write is not asserted.
        let _ = refused.write_all(REQUEST);
        let mut got = Vec::new();
        let _ = refused.read_to_end(&mut got); // failure answer + close
        assert!(
            !got.windows(REPLY.len()).any(|w| w == REPLY),
            "an unreferenced mux must never service an agent request: {got:?}"
        );

        // Ref; the daemon confirms registration with a RefAck.
        ipc.write_all(&encode_mux_frame(MuxTag::SessionRef, b""))
            .unwrap();
        assert_eq!(read_client_frame(&mut ipc).tag, MuxTag::RefAck);
        let deadline = util::now_ms() + 8_000;
        loop {
            ipc.write_all(&encode_mux_frame(MuxTag::Status, b"")).unwrap();
            let frame = read_client_frame(&mut ipc);
            assert_eq!(frame.tag, MuxTag::StatusReply);
            let line = String::from_utf8(frame.payload).unwrap();
            if line.contains("refs=1") {
                break;
            }
            assert!(util::now_ms() < deadline, "ref never landed: {line:?}");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        // Phase 2 — serviceable: the same consumer path round-trips through
        // the daemon's client half to the fake local agent and back.
        let mut served = UnixStream::connect(&well_known).unwrap();
        served
            .set_read_timeout(Some(std::time::Duration::from_secs(8)))
            .unwrap();
        served.write_all(REQUEST).unwrap();
        let mut reply = vec![0u8; REPLY.len()];
        served
            .read_exact(&mut reply)
            .expect("a referenced mux services agent channels");
        assert_eq!(reply, REPLY);

        // Drop the IPC conn: auto-unref -> linger (3 s) -> loop exit.
        drop(ipc);
        daemon
            .join()
            .expect("the daemon loop exits after the linger window");
        // Silence from the departed daemon ends the remote too (Drop
        // semantics on the remote side follow from connection timeout).
        remote.join().expect("the agent-only remote exits on peer silence");
        let _ = agent_thread.join();
        std::fs::remove_dir_all(&local_base).ok();
        std::fs::remove_dir_all(&remote_base).ok();
    }

    /// posh#273 end to end: attach (ref), use the agent, detach (unref), use
    /// it during the linger, then again after both ends have exited — the
    /// operator's case. At each step `posh agent status`'s observation of
    /// the REMOTE agent dir must name the cause: working; no session open
    /// on the client (endpoint up); no session open on the client (endpoint
    /// exited, from its state record). Real `mux_loop` and real
    /// `agent_only_loop` over loopback UDP; the consumer is the command's own
    /// list-identities probe.
    #[test]
    fn agent_status_names_no_session_through_detach_linger_and_exit() {
        use crate::remote::agent_status::{observe, verdict, EndpointEnd, Probe, Verdict};
        use std::io::{Read, Write};
        use std::os::unix::net::{UnixListener, UnixStream};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let local_base = temp_base();
        let remote_base = temp_base();
        let agent_sock = local_base.join("fake-agent.sock");

        // Fake local ssh-agent answering every list-identities with zero
        // keys, until stopped.
        let agent_listener = UnixListener::bind(&agent_sock).unwrap();
        agent_listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let agent_thread = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match agent_listener.accept() {
                        Ok((mut s, _)) => {
                            s.set_nonblocking(false).unwrap();
                            let mut req = [0u8; 5];
                            if s.read_exact(&mut req).is_ok() && req[4] == 11 {
                                let _ = s.write_all(&[0, 0, 0, 5, 12, 0, 0, 0, 0]);
                            }
                        }
                        Err(_) => std::thread::sleep(std::time::Duration::from_millis(5)),
                    }
                }
            })
        };

        let key = crate::remote::crypto::Key::random();
        let (server_conn, port) =
            Connection::server((63840, 63849), &key, Family::Inet).unwrap();
        let endpoint =
            crate::remote::agent::AgentEndpoint::new_mux(&remote_base, "laptop").unwrap();
        // A 4 s peer timeout: the remote exits 4 s after the daemon's last
        // heartbeat, as production does after 60 s. Longer than the 3 s
        // heartbeat interval by a margin, so an idle attached daemon is
        // never mistaken for a silent one (a 3 s timeout ties the cadence).
        let remote = std::thread::spawn(move || {
            crate::remote::server::agent_only_loop(server_conn, endpoint, 4_000)
        });

        let sock_path = local_base.join("dest.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let addr = format!("127.0.0.1:{port}").parse().unwrap();
        let conn = Connection::client(addr, &key).unwrap();
        let daemon = {
            let agent_sock = agent_sock.clone();
            std::thread::spawn(move || {
                mux_loop(
                    listener,
                    conn,
                    Some(&agent_sock),
                    2_000, // linger
                    "test-dest",
                    &mut || panic!("this test never reconnects"),
                    WireLiveness::default(),
                )
            })
        };

        // What a real consumer says at each step, when ssh-add is on PATH
        // (printed for the record, not asserted: its wording is OpenSSH's).
        let ssh_add_says = |step: &str| {
            let out = std::process::Command::new("ssh-add")
                .arg("-l")
                .env("SSH_AUTH_SOCK", remote_base.join("agent").join("sock"))
                .output();
            if let Ok(out) = out {
                eprintln!(
                    "[posh#273] ssh-add -l {step}: exit {:?}: {}{}",
                    out.status.code(),
                    String::from_utf8_lossy(&out.stdout).trim(),
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
        };

        let wait_for = |what: &str, want: &dyn Fn(&Verdict) -> bool| {
            let deadline = util::now_ms() + 10_000;
            loop {
                let obs = observe(&remote_base, None);
                let v = verdict(&obs);
                if want(&v) {
                    return obs;
                }
                assert!(util::now_ms() < deadline, "{what}: last verdict {v:?} from {obs:?}");
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        };

        // Attach: hello + a session ref.
        let mut ipc = UnixStream::connect(&sock_path).unwrap();
        ipc.set_read_timeout(Some(std::time::Duration::from_secs(8)))
            .unwrap();
        let hello = MuxHello {
            pid: std::process::id(),
            stamp: MUX_PROTO_STAMP.to_string(),
        };
        ipc.write_all(&encode_mux_frame(MuxTag::Hello, &hello.encode()))
            .unwrap();
        let _ = read_client_frame(&mut ipc); // HelloAck
        ipc.write_all(&encode_mux_frame(MuxTag::SessionRef, b""))
            .unwrap();
        assert_eq!(read_client_frame(&mut ipc).tag, MuxTag::RefAck);

        // Use: the agent works, and the host says so.
        let working = wait_for("attached", &|v| matches!(v, Verdict::Working { .. }));
        assert_eq!(working.probe, Probe::Keys(0));
        ssh_add_says("while attached");

        // Detach: the ref drops, service is off at once; the endpoint lingers
        // and the host names the cause while it is still up.
        drop(ipc);
        let lingering = wait_for("in the linger", &|v| *v == Verdict::NoSession { ended: false });
        assert_eq!(lingering.probe, Probe::Refused, "a consumer is refused (FAIL, then close)");
        eprintln!("[posh#273] in the linger: {}", crate::remote::agent_status::render(&lingering, &verdict(&lingering)));
        ssh_add_says("in the linger");

        // Past the linger: the daemon exits; the remote exits on silence and
        // leaves agent/sock pointing at a socket nobody listens on.
        daemon.join().expect("the daemon exits after the linger");
        remote.join().expect("the remote exits on peer silence");
        let gone = wait_for("after both exited", &|v| *v == Verdict::NoSession { ended: true });
        assert_eq!(gone.probe, Probe::NoListener, "a consumer gets connection refused");
        let rec = gone.record.as_ref().expect("the state record outlives the endpoint");
        assert_eq!(rec.end, EndpointEnd::PeerSilent);
        assert!(rec.last_served.is_some(), "the record keeps when it last served");
        eprintln!("[posh#273] after exit: {}", crate::remote::agent_status::render(&gone, &verdict(&gone)));
        ssh_add_says("after exit");

        stop.store(true, Ordering::Relaxed);
        let _ = agent_thread.join();
        std::fs::remove_dir_all(&local_base).ok();
        std::fs::remove_dir_all(&remote_base).ok();
    }

    /// posh#273, the operator's ruling 2 end to end: `posh agent keep`
    /// serves the host's agent with no window ever open, a keep whose time
    /// runs out turns service off, a new keep turns it back on, `off` ends
    /// it, and only then does the endpoint linger and exit — after which
    /// `off` finds no endpoint. Real `mux_loop` and real `agent_only_loop`
    /// over loopback UDP, driven through the client seam the verb uses.
    #[test]
    fn agent_keep_serves_with_no_window_until_its_time_runs_out_or_off() {
        use crate::remote::agent_status::{observe, verdict, Probe, Verdict};
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let local_base = temp_base();
        let remote_base = temp_base();
        let agent_sock = local_base.join("fake-agent.sock");

        let agent_listener = UnixListener::bind(&agent_sock).unwrap();
        agent_listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let agent_thread = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match agent_listener.accept() {
                        Ok((mut s, _)) => {
                            s.set_nonblocking(false).unwrap();
                            let mut req = [0u8; 5];
                            if s.read_exact(&mut req).is_ok() && req[4] == 11 {
                                let _ = s.write_all(&[0, 0, 0, 5, 12, 0, 0, 0, 0]);
                            }
                        }
                        Err(_) => std::thread::sleep(std::time::Duration::from_millis(5)),
                    }
                }
            })
        };

        let key = crate::remote::crypto::Key::random();
        let (server_conn, port) =
            Connection::server((63850, 63859), &key, Family::Inet).unwrap();
        let endpoint =
            crate::remote::agent::AgentEndpoint::new_mux(&remote_base, "laptop").unwrap();
        let remote = std::thread::spawn(move || {
            crate::remote::server::agent_only_loop(server_conn, endpoint, 4_000)
        });

        let sock_path = mux_socket_path_in(&local_base, "dest");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let addr = format!("127.0.0.1:{port}").parse().unwrap();
        let conn = Connection::client(addr, &key).unwrap();
        let daemon = {
            let agent_sock = agent_sock.clone();
            std::thread::spawn(move || {
                mux_loop(
                    listener,
                    conn,
                    Some(&agent_sock),
                    6_000, // linger: room to re-keep after the time runs out, under load
                    "dest",
                    &mut || panic!("this test never reconnects"),
                    WireLiveness::default(),
                )
            })
        };

        let keep = |duration_ms: u64| {
            keep_conn(
                &local_base,
                "dest",
                None,
                std::time::Duration::from_secs(8),
                std::time::Duration::from_secs(8),
                KeepRequest { duration_ms },
            )
            .expect("the endpoint answers the keep")
        };
        let status = || {
            let mut s = std::os::unix::net::UnixStream::connect(&sock_path).unwrap();
            s.set_read_timeout(Some(std::time::Duration::from_secs(8))).unwrap();
            let hello = MuxHello { pid: std::process::id(), stamp: MUX_PROTO_STAMP.to_string() };
            s.write_all(&encode_mux_frame(MuxTag::Hello, &hello.encode())).unwrap();
            let _ = read_client_frame(&mut s);
            s.write_all(&encode_mux_frame(MuxTag::Status, b"")).unwrap();
            String::from_utf8(read_client_frame(&mut s).payload).unwrap()
        };
        let wait_for = |what: &str, want: &dyn Fn(&Verdict) -> bool| {
            let deadline = util::now_ms() + 10_000;
            loop {
                let obs = observe(&remote_base, None);
                let v = verdict(&obs);
                if want(&v) {
                    return obs;
                }
                assert!(util::now_ms() < deadline, "{what}: last verdict {v:?} from {obs:?}");
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        };

        // Kept, no window ever opened: the host's agent works.
        let before = util::unix_now_ms();
        let KeepOutcome::Answered(KeepAck::Kept { until_ms }) = keep(3_600_000) else {
            panic!("an hour's keep is set")
        };
        assert!(until_ms >= before + 3_600_000, "the end is wall-clock now + duration");
        let kept = wait_for("kept", &|v| matches!(v, Verdict::Working { .. }));
        assert_eq!(kept.probe, Probe::Keys(0));
        let line = status();
        assert!(line.contains(" refs=0 ") && line.contains(" agent_service=on "), "{line}");
        assert!(!line.contains(" keep=none "), "the keep shows on the status line: {line}");

        // A short keep replaces it; when its time runs out service goes off.
        assert!(matches!(keep(1_500), KeepOutcome::Answered(KeepAck::Kept { .. })));
        let ran_out = wait_for("time ran out", &|v| *v == Verdict::NoSession { ended: false });
        assert_eq!(ran_out.probe, Probe::Refused);
        assert!(status().contains(" keep=none "));

        // Kept again inside the linger: back on. Then off: service off.
        assert!(matches!(keep(3_600_000), KeepOutcome::Answered(KeepAck::Kept { .. })));
        wait_for("kept again", &|v| matches!(v, Verdict::Working { .. }));
        assert_eq!(keep(0), KeepOutcome::Answered(KeepAck::Ended { was_kept: true }));
        wait_for("off", &|v| *v == Verdict::NoSession { ended: false });
        assert_eq!(keep(0), KeepOutcome::Answered(KeepAck::Ended { was_kept: false }));

        // With no keep and no window the endpoint lingers and exits; `off`
        // then finds nothing, and starts nothing.
        daemon.join().expect("the endpoint exits after the linger once the keep is off");
        assert_eq!(keep(0), KeepOutcome::NoEndpoint);
        remote.join().expect("the remote exits on peer silence");

        stop.store(true, Ordering::Relaxed);
        let _ = agent_thread.join();
        std::fs::remove_dir_all(&local_base).ok();
        std::fs::remove_dir_all(&remote_base).ok();
    }

    #[test]
    fn linger_env_parses_seconds_with_default() {
        // POSH_MUX_PERSIST is seconds (the POSH_SERVER_*_TMOUT / ssh
        // ControlPersist convention); internal time is ms. Tested via the pure
        // predicate, never the process environment.
        assert_eq!(DEFAULT_LINGER_MS, 3_600_000, "1 h, ruling r-0a05fb (posh#291)");
        assert_eq!(parse_linger_ms(None), DEFAULT_LINGER_MS);
        assert_eq!(parse_linger_ms(Some("")), DEFAULT_LINGER_MS);
        assert_eq!(parse_linger_ms(Some("junk")), DEFAULT_LINGER_MS);
        assert_eq!(parse_linger_ms(Some("-3")), DEFAULT_LINGER_MS);
        assert_eq!(parse_linger_ms(Some("0")), 0);
        assert_eq!(parse_linger_ms(Some("5")), 5_000);
        assert_eq!(parse_linger_ms(Some(" 120 ")), 120_000);
    }

    #[test]
    fn wire_liveness_probes_after_silence_and_verdicts_on_deadline() {
        let mut live = WireLiveness::default();
        // Quiet but under the silence threshold: no probe, no verdict.
        assert!(!live.probe_due(PROBE_SILENCE_MS - 1, 0));
        assert!(!live.dead(PROBE_SILENCE_MS - 1));
        // Threshold crossed: every heartbeat probes; the deadline arms once,
        // at the FIRST in-doubt heartbeat, not per request.
        assert!(live.probe_due(15_000, 0));
        assert!(live.probe_due(18_000, 0));
        assert!(!live.dead(15_000 + PROBE_TIMEOUT_MS - 1));
        assert!(live.dead(15_000 + PROBE_TIMEOUT_MS), "unanswered past the deadline");
        // An answer clears the doubt (and the armed deadline) entirely.
        live.heard();
        assert!(!live.dead(60_000));
        assert!(!live.probe_due(60_000, 59_000));
        // doubt(): an explicit arm (small resume gap) probes immediately,
        // silence threshold notwithstanding — and once armed, probe_due
        // stays true even against a fresh last_heard reading.
        live.heard();
        live.doubt(65_000);
        assert!(live.probe_due(65_000, 65_000));
        assert!(!live.dead(65_000 + PROBE_TIMEOUT_MS - 1));
        assert!(live.dead(65_000 + PROBE_TIMEOUT_MS));
        // condemn(): the resume fast path is an immediate verdict.
        live.heard();
        live.condemn(70_000);
        assert!(live.dead(70_000));
    }

    #[test]
    fn suspend_gap_reads_only_a_frozen_monotonic_clock() {
        assert_eq!(suspend_gap(1_000, 1_000), None, "clocks agree: no gap");
        assert_eq!(
            suspend_gap(SUSPEND_GAP_MIN_MS + 99, 100),
            None,
            "under two heartbeats of divergence is jitter"
        );
        assert_eq!(suspend_gap(SUSPEND_GAP_MIN_MS + 100, 100), Some(SUSPEND_GAP_MIN_MS));
        // A real overnight suspend: hours of wall time, ms of monotonic —
        // the posh#162 incident shape.
        assert_eq!(suspend_gap(34_200_000, 50), Some(34_199_950));
        assert_eq!(suspend_gap(100, 34_200_000), None, "mono ahead never reads as suspend");
    }

    #[test]
    fn reconnect_backoff_ramps_and_caps() {
        assert_eq!(reconnect_backoff_ms(0), 0, "the first retry is immediate");
        assert_eq!(reconnect_backoff_ms(1), 2_000);
        assert_eq!(reconnect_backoff_ms(2), 5_000);
        assert_eq!(reconnect_backoff_ms(3), 15_000);
        assert_eq!(reconnect_backoff_ms(4), 60_000);
        assert_eq!(reconnect_backoff_ms(u32::MAX), 60_000, "capped forever");
    }

    /// A private 0700 base dir with a SHORT path (the `agent.rs` `temp_base`
    /// pattern): the scratch `$TMPDIR` is too deep for sun_path, so anchor at
    /// `/tmp` like the production `/tmp/posh-<uid>` fallback.
    fn temp_base() -> PathBuf {
        use std::os::unix::fs::DirBuilderExt;
        use std::sync::atomic::{AtomicU32, Ordering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = PathBuf::from(format!("/tmp/posh-mux-{}-{}", std::process::id(), n));
        std::fs::remove_dir_all(&base).ok();
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&base)
            .unwrap();
        base
    }

    #[test]
    fn dest_key_is_stable_and_case_folds_host() {
        assert_eq!(
            dest_key(None, "Example.COM", Family::Auto, None),
            dest_key(None, "example.com", Family::Auto, None),
        );
        // Same inputs twice ⇒ byte-identical key.
        assert_eq!(
            dest_key(Some("me"), "example.com", Family::Inet, Some("60000:61000")),
            dest_key(Some("me"), "example.com", Family::Inet, Some("60000:61000")),
        );
    }

    fn canon_of(user: &str, host: &str, port: u16, extra: &str) -> endpoint_name::Canon {
        let dump = format!("user {user}\nhostname {host}\nport {port}\n{extra}");
        endpoint_name::canonicalize(&endpoint_name::parse_ssh_g(&dump), Some(host)).unwrap()
    }

    #[test]
    fn endpoint_key_shares_one_key_across_spellings_and_splits_on_difference() {
        let key = |c: Option<&endpoint_name::Canon>, typed: &str| {
            endpoint_key_from(typed, c, Family::Auto, None)
        };
        let short = canon_of("me", "box.example.net", 22, "");
        let full = canon_of("me", "Box.Example.Net", 22, "");
        assert_eq!(key(Some(&short), "box"), key(Some(&full), "me@box.example.net"));
        assert_ne!(
            key(Some(&short), "box"),
            key(Some(&canon_of("you", "box.example.net", 22, "")), "box")
        );
        assert_ne!(
            key(Some(&short), "box"),
            key(Some(&canon_of("me", "box.example.net", 2222, "")), "box")
        );
        assert_ne!(
            key(Some(&short), "box"),
            key(
                Some(&canon_of("me", "box.example.net", 22, "proxyjump bastion\n")),
                "box"
            )
        );
        // Doubt: no identity ⇒ today's key, byte for byte.
        assert_eq!(
            key(None, "me@Box"),
            dest_key(Some("me"), "Box", Family::Auto, None)
        );
        assert_eq!(key(None, "box"), dest_key(None, "box", Family::Auto, None));
    }

    #[test]
    fn spellings_are_recorded_once_and_listed_and_an_old_key_endpoint_has_none() {
        let dir = temp_base();
        let sock = mux_socket_path_in(&dir, "k");
        assert_eq!(ls_annotation(&sock), "", "no sidecar ⇒ the line is unchanged");
        note_spelling(&sock, "box");
        note_spelling(&sock, "me@box.example.net");
        note_spelling(&sock, "box");
        let seen = std::fs::read_to_string(spellings_sidecar(&sock)).unwrap();
        assert_eq!(seen, "box\nme@box.example.net\n");
        assert!(ls_annotation(&sock).ends_with("spellings=box,me@box.example.net"));
        for i in 0..40 {
            note_spelling(&sock, &format!("h{i}"));
        }
        assert!(std::fs::read_to_string(spellings_sidecar(&sock)).unwrap().lines().count() <= MAX_SPELLINGS);
    }

    #[test]
    fn dest_key_distinguishes_user_from_default() {
        assert_ne!(
            dest_key(Some("root"), "example.com", Family::Auto, None),
            dest_key(None, "example.com", Family::Auto, None),
        );
    }

    #[test]
    fn dest_key_distinguishes_family() {
        let auto = dest_key(None, "example.com", Family::Auto, None);
        let v4 = dest_key(None, "example.com", Family::Inet, None);
        let v6 = dest_key(None, "example.com", Family::Inet6, None);
        assert_ne!(auto, v4);
        assert_ne!(auto, v6);
        assert_ne!(v4, v6);
    }

    #[test]
    fn dest_key_distinguishes_port_ranges() {
        let none = dest_key(None, "example.com", Family::Auto, None);
        let a = dest_key(None, "example.com", Family::Auto, Some("60000:61000"));
        let b = dest_key(None, "example.com", Family::Auto, Some("62000:62099"));
        assert_ne!(none, a);
        assert_ne!(a, b);
    }

    #[test]
    fn hostile_host_yields_safe_slug_without_traversal() {
        let key = dest_key(Some("ev il"), "../..//etc passwd\x01ü", Family::Auto, None);
        assert!(
            key.bytes().all(
                |b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-'
            ),
            "unsafe byte survived: {key:?}"
        );
        assert!(!key.contains('/'), "path separator survived: {key:?}");
        // The key is a single path component: joining it never escapes mux/.
        let joined = Path::new("/base/mux").join(format!("{key}.sock"));
        assert!(joined.starts_with("/base/mux"));
    }

    #[test]
    fn sanitize_id_keeps_safe_bytes_and_maps_the_rest() {
        assert_eq!(sanitize_id("host-1.example_X"), "host-1.example_X");
        assert_eq!(sanitize_id("a b/c:d@e"), "a-b-c-d-e");
        // Multi-byte UTF-8: every byte outside the safe set maps to '-'.
        assert_eq!(sanitize_id("ü"), "--");
        assert_eq!(sanitize_id(""), "");
    }

    #[test]
    fn endpoint_status_ls_reports_live_stale_and_empty() {
        use std::io::Write as _;
        let dir = temp_base(); // stands in for the agent/ dir
        assert_eq!(endpoint_status_ls_in(&dir).unwrap(), ENDPOINT_LS_EMPTY);
        // Live: answered connect → one line → EOF (the RFC 0013 §4 shape).
        let live = UnixListener::bind(dir.join("mux-alpha.status.sock")).unwrap();
        let answer = std::thread::spawn(move || {
            if let Ok((mut s, _)) = live.accept() {
                let _ = s.write_all(b"posh 9.9.9+cafef00 owns_agent_sock=true\n");
            }
        });
        // Stale: bound then dropped — connect refused. And a non-status
        // sibling (the agent socket itself) must be skipped.
        drop(UnixListener::bind(dir.join("mux-beta.status.sock")).unwrap());
        std::fs::write(dir.join("mux-alpha.sock"), b"").unwrap();
        let out = endpoint_status_ls_in(&dir).unwrap();
        answer.join().unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 2, "one line per status socket, sorted: {out}");
        assert!(lines[0].starts_with("endpoint mux-alpha: posh 9.9.9"), "{out}");
        assert!(lines[1].starts_with("endpoint mux-beta: stale ("), "{out}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn mux_ls_reports_live_stale_and_empty() {
        let dir = temp_base();
        assert_eq!(mux_ls_in(&dir).unwrap(), "no mux endpoints\n");
        // One live in-process daemon, one dead socket (bound then dropped —
        // connect refused), one non-.sock sibling that must be skipped.
        let (daemon, _server) = start_inprocess_daemon(&dir, "lslive", 2_500, (63660, 63669));
        drop(UnixListener::bind(mux_socket_path_in(&dir, "lsdead")).unwrap());
        std::fs::write(dir.join("lslive.pid"), b"1").unwrap();
        let out = mux_ls_in(&dir).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 2, "one line per socket, sorted: {out}");
        assert!(lines[0].starts_with("mux lsdead: stale ("), "{out}");
        // The live line leads with the daemon's own build (self=) — the
        // field whose ABSENCE marks a stale pre-upgrade daemon.
        assert!(lines[1].starts_with("mux lslive: self="), "{out}");
        assert!(lines[1].contains(" state="), "{out}");
        assert!(
            lines[1].contains("refs=0") && lines[1].contains("cwnd="),
            "the live line is the daemon's own status one-liner: {out}"
        );
        daemon.join().unwrap(); // observer probes never reset the linger
        std::fs::remove_dir_all(&dir).ok();
    }

    /// FDR 0016: the picker's host set is the LIVE endpoints that recorded
    /// their destination — a dead socket and a live daemon without the
    /// sidecar (pre-FDR-0016) are both skipped.
    #[test]
    fn live_endpoint_dests_names_only_live_daemons_with_a_sidecar() {
        let dir = temp_base();
        assert!(live_endpoint_dests_in(&dir).unwrap().is_empty());
        let (daemon, _server) = start_inprocess_daemon(&dir, "named", 2_500, (63670, 63679));
        std::fs::write(dest_sidecar(&mux_socket_path_in(&dir, "named")), "me@box.example\n")
            .unwrap();
        // Dead socket WITH a sidecar: not live, so not listed.
        drop(UnixListener::bind(mux_socket_path_in(&dir, "dead")).unwrap());
        std::fs::write(dest_sidecar(&mux_socket_path_in(&dir, "dead")), "dead.example").unwrap();
        assert_eq!(live_endpoint_dests_in(&dir).unwrap(), vec!["me@box.example".to_string()]);
        daemon.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    /// posh#273 review: a keep reaches the endpoint an attach with `-4`
    /// started (key `box-4`), not only the default key, and never a dead
    /// socket or another host whose slug merely starts the same way.
    #[test]
    fn a_keep_finds_every_live_endpoint_for_the_host_by_its_dest() {
        let dir = temp_base();
        let (four, _s4) = start_inprocess_daemon(&dir, "box-4", 2_500, (63860, 63869));
        let (other, _s2) = start_inprocess_daemon(&dir, "box-2", 2_500, (63870, 63879));
        std::fs::write(dest_sidecar(&mux_socket_path_in(&dir, "box-4")), "box\n").unwrap();
        std::fs::write(dest_sidecar(&mux_socket_path_in(&dir, "box-2")), "box-2\n").unwrap();
        drop(UnixListener::bind(mux_socket_path_in(&dir, "box")).unwrap());
        std::fs::write(dest_sidecar(&mux_socket_path_in(&dir, "box")), "box").unwrap();

        assert_eq!(live_keys_for_dest(&dir, "BOX"), vec!["box-4".to_string()]);
        assert!(live_keys_for_dest(&dir, "me@box").is_empty(), "the user must match");

        let keep = |duration_ms| {
            keep_conn(
                &dir,
                "box-4",
                None,
                std::time::Duration::from_secs(8),
                std::time::Duration::from_secs(8),
                KeepRequest { duration_ms },
            )
            .unwrap()
        };
        assert!(matches!(keep(3_600_000), KeepOutcome::Answered(KeepAck::Kept { .. })));
        assert_eq!(keep(0), KeepOutcome::Answered(KeepAck::Ended { was_kept: true }));
        four.join().unwrap();
        other.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn mux_dir_at_creates_private_hardened_dir() {
        use std::os::unix::fs::MetadataExt;
        let base = temp_base();
        let dir = mux_dir_at(&base).unwrap();
        assert_eq!(dir, base.join("mux"));
        let mode = std::fs::metadata(&dir).unwrap().mode();
        assert_eq!(mode & 0o777, 0o700, "mux/ must be private, got {mode:o}");
        // Idempotent: a second call on the existing dir succeeds.
        assert_eq!(mux_dir_at(&base).unwrap(), dir);
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn mux_dir_at_rejects_symlinked_mux_dir() {
        // A pre-planted symlink at <base>/mux must be refused by the shared
        // #7 hardening rather than followed — same contract as agent/.
        let base = temp_base();
        let elsewhere = base.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, base.join("mux")).unwrap();
        assert!(mux_dir_at(&base).is_err());
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn mux_socket_path_lands_under_mux_dir_with_sock_suffix() {
        let base = temp_base();
        let dir = mux_dir_at(&base).unwrap();
        // The pub fn resolves the base from env; the join it performs is the
        // pure seam pinned here.
        let path = mux_socket_path_in(&dir, "example.com-4");
        assert_eq!(path, base.join("mux").join("example.com-4.sock"));
        std::fs::remove_dir_all(&base).ok();
    }

    // --- The client half (M1 Task 4): ensure_mux over the in-process Task 3
    // daemon loop — no forking; the spawn seam stands in for run_daemon. ---

    /// Binds `<dir>/<key>.sock` and runs the REAL [`mux_loop`] on a thread
    /// over a loopback UDP pair whose server half is merely held (the
    /// daemon's heartbeats go unanswered, which the loop tolerates) — the
    /// in-process stand-in for [`run_daemon`]'s grandchild.
    fn start_inprocess_daemon(
        dir: &Path,
        key: &str,
        linger_ms: u64,
        ports: (u16, u16),
    ) -> (std::thread::JoinHandle<()>, Connection) {
        let agent = dir.join("no-agent.sock");
        start_inprocess_daemon_with(dir, key, linger_ms, ports, Some(agent))
    }

    /// [`start_inprocess_daemon`] with `None` for `agent`: a SESSION-ONLY
    /// endpoint, what a forwarding-off attach ensures.
    fn start_inprocess_session_only_daemon(
        dir: &Path,
        key: &str,
        linger_ms: u64,
        ports: (u16, u16),
    ) -> (std::thread::JoinHandle<()>, Connection) {
        start_inprocess_daemon_with(dir, key, linger_ms, ports, None)
    }

    fn start_inprocess_daemon_with(
        dir: &Path,
        key: &str,
        linger_ms: u64,
        ports: (u16, u16),
        agent: Option<PathBuf>,
    ) -> (std::thread::JoinHandle<()>, Connection) {
        let ukey = crate::remote::crypto::Key::random();
        let (server_conn, port) = Connection::server(ports, &ukey, Family::Inet).unwrap();
        let listener = UnixListener::bind(mux_socket_path_in(dir, key)).unwrap();
        let addr = format!("127.0.0.1:{port}").parse().unwrap();
        let conn = Connection::client(addr, &ukey).unwrap();
        let key = key.to_string();
        let handle = std::thread::spawn(move || {
            mux_loop(
                listener,
                conn,
                agent.as_deref(),
                linger_ms,
                &key,
                &mut || panic!("this test never reconnects"),
                WireLiveness::default(),
            )
        });
        (handle, server_conn)
    }

    /// A hello-completed observer conn for `MuxStatus` queries (holds no ref).
    fn ipc_observer(path: &Path) -> std::os::unix::net::UnixStream {
        use std::io::Write;
        let mut s = std::os::unix::net::UnixStream::connect(path).unwrap();
        s.set_read_timeout(Some(std::time::Duration::from_secs(8))).unwrap();
        let hello = MuxHello {
            pid: 1,
            stamp: MUX_PROTO_STAMP.to_string(),
        };
        s.write_all(&encode_mux_frame(MuxTag::Hello, &hello.encode())).unwrap();
        assert_eq!(read_client_frame(&mut s).tag, MuxTag::HelloAck);
        s
    }

    fn ipc_status(s: &mut std::os::unix::net::UnixStream) -> String {
        use std::io::Write;
        s.write_all(&encode_mux_frame(MuxTag::Status, b"")).unwrap();
        let f = read_client_frame(s);
        assert_eq!(f.tag, MuxTag::StatusReply);
        String::from_utf8(f.payload).unwrap()
    }

    /// Polls `MuxStatus` until the summary contains `needle` (bounded).
    fn wait_status_contains(s: &mut std::os::unix::net::UnixStream, needle: &str) {
        let deadline = util::now_ms() + 8_000;
        loop {
            let line = ipc_status(s);
            if line.contains(needle) {
                return;
            }
            assert!(util::now_ms() < deadline, "status never showed {needle:?}: {line:?}");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    // --- M2 session-channel routing (Task 2): the daemon side driven over
    // the in-process harness; the test plays the remote peer on the wire. ---

    /// Receives assembled instructions on the test's server connection until
    /// `pred` accepts one (bounded). Heartbeats ride bare `SESSION_CHANNEL`
    /// and are skipped by predicates keyed on ordinals >= 2.
    fn recv_wire_until(
        server: &mut Connection,
        assembly: &mut sync::FragmentAssembly,
        mut pred: impl FnMut(channel::ChannelId, &[u8]) -> bool,
    ) -> (channel::ChannelId, Vec<u8>) {
        let deadline = util::now_ms() + 8_000;
        loop {
            assert!(util::now_ms() < deadline, "wire instruction never arrived");
            match server.recv() {
                Ok(Some(payload)) => {
                    let Ok(frag) = sync::Fragment::from_bytes(&payload) else { continue };
                    let Some(assembled) = assembly.add(frag) else { continue };
                    let Some((chan, message)) = channel::open_any_instruction(true, &assembled)
                    else {
                        continue;
                    };
                    if pred(chan, message) {
                        return (chan, message.to_vec());
                    }
                }
                Ok(None) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(e) => panic!("server recv: {e}"),
            }
        }
    }

    /// Sends one micro-enveloped session instruction from the test's remote
    /// peer toward the mux daemon.
    fn send_wire(
        server: &mut Connection,
        fragmenter: &mut sync::Fragmenter,
        chan: channel::ChannelId,
        kind: u8,
        body: &[u8],
    ) {
        let mut payload = vec![kind];
        payload.extend_from_slice(body);
        let wire = channel::seal_on(true, chan, &payload);
        for frag in fragmenter.make_fragments(&wire, sync::FRAGMENT_CONTENTS_MAX) {
            let _ = server.send(&frag.to_bytes());
        }
    }

    /// Answers a heartbeat ident request from the test's remote peer: one
    /// Empty frame carrying the given ident on the reserved session channel.
    fn send_ident_frame(server: &mut Connection, version: &str, sha: &str) {
        use crate::remote::caps;
        let ident = caps::encode_server_ident(&caps::ServerIdent {
            version: version.into(),
            git_sha: sha.into(),
            pid: 77,
            start_unix_ms: 1,
        });
        let frame = sync::ServerFrame {
            flags: 0,
            caps: vec![ident],
            frame_num: 0,
            input_ack: 0,
            echo_ack: 0,
            body: sync::FrameBody::Empty,
        };
        let encoded = frame.encode();
        let wire = channel::seal_on(true, channel::SESSION_CHANNEL, &encoded);
        let mut fragmenter = sync::Fragmenter::new();
        for frag in fragmenter.make_fragments(&wire, sync::FRAGMENT_CONTENTS_MAX) {
            let _ = server.send(&frag.to_bytes());
        }
    }

    /// Bounded wait for a heartbeat carrying the RFC 0013 ident request on
    /// the reserved channel (the shape both the request-until-held phase and
    /// the posh#162 probe produce).
    fn recv_ident_request(server: &mut Connection, assembly: &mut sync::FragmentAssembly) {
        use crate::remote::caps;
        recv_wire_until(server, assembly, |c, m| {
            c == channel::SESSION_CHANNEL
                && sync::ClientMessage::decode(m)
                    .is_ok_and(|cm| caps::find(&cm.caps, caps::CAP_SERVER_IDENT).is_some())
        });
    }

    /// Hello + SessionOpen over the IPC socket; returns the stream and the
    /// granted wire ordinal.
    fn ipc_open_session(path: &Path, target: &[u8]) -> (std::os::unix::net::UnixStream, u64) {
        use std::io::Write;
        let mut s = ipc_observer(path);
        s.write_all(&encode_mux_frame(MuxTag::SessionOpen, target)).unwrap();
        loop {
            let f = read_client_frame(&mut s);
            if f.tag == MuxTag::SessionOpenAck {
                match MuxSessionOpenAck::decode(&f.payload).unwrap() {
                    MuxSessionOpenAck::Granted { ordinal } => return (s, ordinal),
                    MuxSessionOpenAck::Refused { reason } => panic!("refused: {reason}"),
                }
            }
        }
    }

    #[test]
    fn daemon_requests_ident_and_reports_the_remote_build() {
        let dir = temp_base();
        let (daemon, mut server) = start_inprocess_daemon(&dir, "ident", 3_000, (63970, 63979));
        // While no remote ident is held, the heartbeat carries the RFC 0013
        // §3 request on the reserved session channel. Answer with one Empty
        // frame carrying a distinctive ident.
        let mut assembly = sync::FragmentAssembly::new();
        recv_ident_request(&mut server, &mut assembly);
        send_ident_frame(&mut server, "9.9.9", "cafef00");
        // The status line reports the remote build (mux ls's new column).
        let mut obs = ipc_observer(&mux_socket_path_in(&dir, "ident"));
        wait_status_contains(&mut obs, "remote=9.9.9+cafef00");
        drop(obs);
        daemon.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The posh#162 reconnect cycle over the in-process harness: a held
    /// ident, a permanently-silent peer, the compressed-threshold probe
    /// verdict, a failed first establish attempt (the backoff path), and a
    /// second fake peer proving the swapped wire live end-to-end — the
    /// cleared ident is re-requested over it and the NEW remote's answer
    /// lands on the status line.
    #[test]
    fn dead_wire_verdict_reconnects_and_relearns_the_ident() {
        use std::io::Write;
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::sync::Arc;

        let dir = temp_base();
        // Peer 1 (falls permanently silent) and peer 2 (the reconnect
        // target) — distinct keys, so a swapped wire that still spoke to
        // peer 1's key could never satisfy peer 2's assertions.
        let ukey1 = crate::remote::crypto::Key::random();
        let (mut server1, port1) =
            Connection::server((63980, 63989), &ukey1, Family::Inet).unwrap();
        let ukey2 = crate::remote::crypto::Key::random();
        let (mut server2, port2) =
            Connection::server((63980, 63989), &ukey2, Family::Inet).unwrap();

        let listener = UnixListener::bind(mux_socket_path_in(&dir, "reconn")).unwrap();
        let addr1 = format!("127.0.0.1:{port1}").parse().unwrap();
        let conn = Connection::client(addr1, &ukey1).unwrap();
        let agent = dir.join("no-agent.sock");
        let attempts = Arc::new(AtomicU32::new(0));
        let daemon = {
            let attempts = Arc::clone(&attempts);
            std::thread::spawn(move || {
                let addr2 = format!("127.0.0.1:{port2}").parse().unwrap();
                mux_loop(
                    listener,
                    conn,
                    Some(&agent),
                    0, // linger 0: the IPC ref below is what pins the daemon
                    "reconn",
                    &mut || {
                        // Attempt 0 fails (exercising the backoff schedule);
                        // attempt 1 establishes toward peer 2.
                        if attempts.fetch_add(1, Ordering::Relaxed) == 0 {
                            return Err(util::Error::from("first attempt refused"));
                        }
                        Connection::client(addr2, &ukey2)
                    },
                    // Compressed thresholds: probe after 1 s of silence,
                    // verdict 1 s unanswered — the production constants are
                    // pinned by the WireLiveness unit test.
                    WireLiveness::with_thresholds(1_000, 1_000),
                )
            })
        };

        // Pin the daemon with a real ref (linger 0 exits at refs=0).
        let mut ipc = ipc_observer(&mux_socket_path_in(&dir, "reconn"));
        ipc.write_all(&encode_mux_frame(MuxTag::SessionRef, b"")).unwrap();
        assert_eq!(read_client_frame(&mut ipc).tag, MuxTag::RefAck);

        // Phase 1: answer the ident request so an ident is HELD — the
        // dead-wire verdict must then CLEAR it (the #162 staleness fix).
        let mut assembly1 = sync::FragmentAssembly::new();
        recv_ident_request(&mut server1, &mut assembly1);
        send_ident_frame(&mut server1, "9.9.9", "cafef00");
        wait_status_contains(&mut ipc, "remote=9.9.9+cafef00");

        // Phase 2: peer 1 never speaks again. The probe arms, the verdict
        // lands, attempt 0 fails, attempt 1 (post-backoff) swaps the wire —
        // and the daemon's re-requests reach peer 2, proving the NEW
        // connection both sends and receives.
        let mut assembly2 = sync::FragmentAssembly::new();
        recv_ident_request(&mut server2, &mut assembly2);
        send_ident_frame(&mut server2, "8.8.8", "beefbee");
        wait_status_contains(&mut ipc, "remote=8.8.8+beefbee");
        wait_status_contains(&mut ipc, "state=connected");
        assert_eq!(
            attempts.load(Ordering::Relaxed),
            2,
            "one refused establish, then the successful one"
        );

        drop(ipc); // refs -> 0, linger 0: the daemon exits
        daemon.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn session_open_allocates_channel_acks_and_refs() {
        let dir = temp_base();
        let (daemon, mut server) = start_inprocess_daemon(&dir, "m2open", 1_000, (63700, 63709));
        let (ipc, ordinal) = ipc_open_session(&mux_socket_path_in(&dir, "m2open"), b"box:dev");
        assert!(ordinal >= 2, "ordinal 1 is the reserved heartbeat stream, got {ordinal}");
        let mut obs = ipc_observer(&mux_socket_path_in(&dir, "m2open"));
        wait_status_contains(&mut obs, "refs=1 ");
        // The status line counts the riding session channel — the client-host
        // mirror of the endpoint's `session_channels=` (how "did my terminals
        // actually take the mux" reads from `mux ls`).
        wait_status_contains(&mut obs, "session_channels=1 ");
        // The wire OPEN carries the target (RFC 0011 §3.3), retransmitted
        // until confirmed — the remote peer sees it.
        let mut assembly = sync::FragmentAssembly::new();
        let (chan, msg) = recv_wire_until(&mut server, &mut assembly, |c, m| {
            c.kind() == channel::KIND_SESSION
                && c.ordinal() == ordinal
                && m.first() == Some(&SESSION_WIRE_OPEN)
        });
        assert_eq!(&msg[1..], b"box:dev");
        assert_eq!(chan.ordinal(), ordinal);
        drop(ipc);
        wait_status_contains(&mut obs, "refs=0 ");
        wait_status_contains(&mut obs, "session_channels=0 ");
        drop(obs);
        daemon.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn session_msg_routes_to_the_wire_and_frames_route_back() {
        use std::io::Write;
        let dir = temp_base();
        let (daemon, mut server) = start_inprocess_daemon(&dir, "m2msg", 1_000, (63710, 63719));
        let (mut ipc, ordinal) = ipc_open_session(&mux_socket_path_in(&dir, "m2msg"), b"box:a");
        let mut assembly = sync::FragmentAssembly::new();
        let mut fragmenter = sync::Fragmenter::new();
        // A message sent BEFORE confirmation queues: the wire shows the OPEN
        // first, the message right behind it (posh#284), and the message
        // again when the remote's first reply confirms the channel.
        ipc.write_all(&encode_mux_frame(MuxTag::SessionMsg, b"early input")).unwrap();
        let (chan, _) = recv_wire_until(&mut server, &mut assembly, |c, m| {
            c.ordinal() == ordinal && m.first() == Some(&SESSION_WIRE_OPEN)
        });
        // Confirm by answering with a frame; the mux must (a) deliver it to
        // the IPC conn with the srtt prefix and (b) flush the queued input.
        send_wire(&mut server, &mut fragmenter, chan, SESSION_WIRE_DATA, b"first frame");
        loop {
            let f = read_client_frame(&mut ipc);
            if f.tag == MuxTag::SessionFrame {
                let (_srtt, body) = decode_session_frame(&f.payload).unwrap();
                assert_eq!(body, b"first frame");
                break;
            }
        }
        let (_, early) = recv_wire_until(&mut server, &mut assembly, |c, m| {
            c.ordinal() == ordinal && m.first() == Some(&SESSION_WIRE_DATA)
        });
        assert_eq!(&early[1..], b"early input", "queued input flushes on confirmation");
        // Post-confirmation messages relay immediately.
        ipc.write_all(&encode_mux_frame(MuxTag::SessionMsg, b"live input")).unwrap();
        let (_, live) = recv_wire_until(&mut server, &mut assembly, |c, m| {
            c.ordinal() == ordinal
                && m.first() == Some(&SESSION_WIRE_DATA)
                && &m[1..] == b"live input"
        });
        assert_eq!(&live[1..], b"live input");
        drop(ipc);
        daemon.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A wire session frame LARGER than one fragment (a real TUI redraw)
    /// must reassemble in the mux daemon and reach the IPC conn intact —
    /// isolates the wire→local-daemon→IPC leg of the "large frames vanish"
    /// wedge (vim/sc-list screens are multi-fragment; echoes are not).
    #[test]
    fn session_frames_larger_than_one_fragment_route_to_ipc() {
        use std::io::Write;
        let dir = temp_base();
        let (daemon, mut server) = start_inprocess_daemon(&dir, "m2big", 1_000, (63820, 63829));
        let (mut ipc, ordinal) = ipc_open_session(&mux_socket_path_in(&dir, "m2big"), b"box:big");
        let mut assembly = sync::FragmentAssembly::new();
        let mut fragmenter = sync::Fragmenter::new();
        ipc.write_all(&encode_mux_frame(MuxTag::SessionMsg, b"poke")).unwrap();
        let (chan, _) = recv_wire_until(&mut server, &mut assembly, |c, m| {
            c.ordinal() == ordinal && m.first() == Some(&SESSION_WIRE_OPEN)
        });
        let big = sync::multi_fragment_payload();
        send_wire(&mut server, &mut fragmenter, chan, SESSION_WIRE_DATA, &big);
        loop {
            let f = read_client_frame(&mut ipc);
            if f.tag == MuxTag::SessionFrame {
                let (_srtt, body) = decode_session_frame(&f.payload).unwrap();
                assert_eq!(body, big, "the multi-fragment frame must arrive intact");
                break;
            }
        }
        drop(ipc);
        daemon.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn two_ipc_conns_get_disjoint_channels_and_isolated_frames() {
        let dir = temp_base();
        let (daemon, mut server) = start_inprocess_daemon(&dir, "m2iso", 1_000, (63720, 63729));
        let path = mux_socket_path_in(&dir, "m2iso");
        let (mut ipc_a, ord_a) = ipc_open_session(&path, b"box:a");
        let (mut ipc_b, ord_b) = ipc_open_session(&path, b"box:b");
        assert_ne!(ord_a, ord_b, "channels are disjoint");
        let mut assembly = sync::FragmentAssembly::new();
        let mut fragmenter = sync::Fragmenter::new();
        let (chan_a, _) = recv_wire_until(&mut server, &mut assembly, |c, m| {
            c.ordinal() == ord_a && m.first() == Some(&SESSION_WIRE_OPEN)
        });
        let (chan_b, _) = recv_wire_until(&mut server, &mut assembly, |c, m| {
            c.ordinal() == ord_b && m.first() == Some(&SESSION_WIRE_OPEN)
        });
        // One frame to each channel: each IPC conn sees exactly its own.
        send_wire(&mut server, &mut fragmenter, chan_a, SESSION_WIRE_DATA, b"for a");
        send_wire(&mut server, &mut fragmenter, chan_b, SESSION_WIRE_DATA, b"for b");
        let fa = loop {
            let f = read_client_frame(&mut ipc_a);
            if f.tag == MuxTag::SessionFrame {
                break decode_session_frame(&f.payload).unwrap().1.to_vec();
            }
        };
        let fb = loop {
            let f = read_client_frame(&mut ipc_b);
            if f.tag == MuxTag::SessionFrame {
                break decode_session_frame(&f.payload).unwrap().1.to_vec();
            }
        };
        assert_eq!(fa, b"for a");
        assert_eq!(fb, b"for b");
        drop(ipc_a);
        drop(ipc_b);
        daemon.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ipc_conn_drop_closes_its_wire_channel_and_unrefs() {
        let dir = temp_base();
        let (daemon, mut server) = start_inprocess_daemon(&dir, "m2drop", 1_000, (63730, 63739));
        let path = mux_socket_path_in(&dir, "m2drop");
        let (ipc, ordinal) = ipc_open_session(&path, b"box:gone");
        let mut obs = ipc_observer(&path);
        wait_status_contains(&mut obs, "refs=1 ");
        let mut assembly = sync::FragmentAssembly::new();
        recv_wire_until(&mut server, &mut assembly, |c, m| {
            c.ordinal() == ordinal && m.first() == Some(&SESSION_WIRE_OPEN)
        });
        // Dropping the IPC conn owes the wire a CLOSE and releases the ref.
        drop(ipc);
        recv_wire_until(&mut server, &mut assembly, |c, m| {
            c.ordinal() == ordinal && m.first() == Some(&SESSION_WIRE_CLOSE)
        });
        wait_status_contains(&mut obs, "refs=0 ");
        drop(obs);
        daemon.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    /// posh#284 finding 4: the client's first message rides right after the
    /// OPEN, before any confirm, so the remote links the session in one RTT
    /// instead of waiting for the confirm round trip.
    #[test]
    fn first_session_data_rides_right_after_the_open() {
        use std::io::Write;
        let dir = temp_base();
        let (daemon, mut server) = start_inprocess_daemon(&dir, "m2eager", 2_000, (63880, 63889));
        let (mut ipc, ordinal) = ipc_open_session(&mux_socket_path_in(&dir, "m2eager"), b"box:e");
        ipc.write_all(&encode_mux_frame(MuxTag::SessionMsg, b"size and caps")).unwrap();
        let mut assembly = sync::FragmentAssembly::new();
        recv_wire_until(&mut server, &mut assembly, |c, m| {
            c.ordinal() == ordinal && m.first() == Some(&SESSION_WIRE_OPEN)
        });
        // No confirm is ever sent: the DATA must still arrive.
        let (_, data) = recv_wire_until(&mut server, &mut assembly, |c, m| {
            c.ordinal() == ordinal && m.first() == Some(&SESSION_WIRE_DATA)
        });
        assert_eq!(&data[1..], b"size and caps");
        drop(ipc);
        daemon.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    /// posh#284 finding 4: a lost OPEN loses its DATA too, so every OPEN
    /// retransmit carries the newest queued message again.
    #[test]
    fn an_open_retransmit_carries_the_newest_queued_data_again() {
        use std::io::Write;
        let dir = temp_base();
        let (daemon, mut server) = start_inprocess_daemon(&dir, "m2eagr", 3_000, (63890, 63899));
        let (mut ipc, ordinal) = ipc_open_session(&mux_socket_path_in(&dir, "m2eagr"), b"box:r");
        ipc.write_all(&encode_mux_frame(MuxTag::SessionMsg, b"older")).unwrap();
        ipc.write_all(&encode_mux_frame(MuxTag::SessionMsg, b"newest")).unwrap();
        let mut assembly = sync::FragmentAssembly::new();
        // Skip to the second OPEN (a retransmit), then the DATA after it.
        for _ in 0..2 {
            recv_wire_until(&mut server, &mut assembly, |c, m| {
                c.ordinal() == ordinal && m.first() == Some(&SESSION_WIRE_OPEN)
            });
        }
        let (_, data) = recv_wire_until(&mut server, &mut assembly, |c, m| {
            c.ordinal() == ordinal && m.first() == Some(&SESSION_WIRE_DATA)
        });
        assert_eq!(&data[1..], b"newest", "the retransmit carries the newest message");
        drop(ipc);
        daemon.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_first_open_is_sent_twice_then_on_the_rto() {
        assert_eq!(open_resend_interval(1, 1_000, true), FIRST_OPEN_COPY_MS);
        assert_eq!(open_resend_interval(2, 1_000, true), 1_000, "later retransmits keep the RTO");
        assert_eq!(open_resend_interval(1, 1_000, false), 1_000, "gate off: one send per RTO");
    }

    /// posh#284 finding 3a over the harness: two OPEN copies well inside one
    /// pre-sample RTO (1 s), before any answer.
    #[test]
    fn the_first_open_copy_reaches_the_peer_before_one_rto() {
        let dir = temp_base();
        let (daemon, mut server) = start_inprocess_daemon(&dir, "m2twice", 2_000, (63900, 63909));
        let (ipc, ordinal) = ipc_open_session(&mux_socket_path_in(&dir, "m2twice"), b"box:2");
        let mut assembly = sync::FragmentAssembly::new();
        recv_wire_until(&mut server, &mut assembly, |c, m| {
            c.ordinal() == ordinal && m.first() == Some(&SESSION_WIRE_OPEN)
        });
        let first_at = util::now_ms();
        recv_wire_until(&mut server, &mut assembly, |c, m| {
            c.ordinal() == ordinal && m.first() == Some(&SESSION_WIRE_OPEN)
        });
        let gap = util::now_ms() - first_at;
        assert!(gap < 500, "the copy came {gap} ms after the first OPEN");
        drop(ipc);
        daemon.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn eager_open_gate_is_default_on_with_off_switch() {
        for v in [None, Some(""), Some("1"), Some("yes")] {
            assert!(eager_open_from(v), "{v:?} keeps the eager open on");
        }
        for v in ["0", "false", "off", "no"] {
            assert!(!eager_open_from(Some(v)), "{v:?} holds DATA until the confirm");
        }
    }

    #[test]
    fn open_retransmits_target_until_acked() {
        let dir = temp_base();
        let (daemon, mut server) = start_inprocess_daemon(&dir, "m2retx", 2_000, (63740, 63749));
        let (ipc, ordinal) = ipc_open_session(&mux_socket_path_in(&dir, "m2retx"), b"box:slow");
        let mut assembly = sync::FragmentAssembly::new();
        let mut fragmenter = sync::Fragmenter::new();
        // Two OPENs without an answer proves the RTO retransmit; both carry
        // the target (subsequent instructions never repeat it — §3.3 — so
        // both being OPEN-marked shows these are retransmissions).
        for _ in 0..2 {
            let (_, m) = recv_wire_until(&mut server, &mut assembly, |c, m| {
                c.ordinal() == ordinal && m.first() == Some(&SESSION_WIRE_OPEN)
            });
            assert_eq!(&m[1..], b"box:slow");
        }
        // Answer: the retransmits stop (bounded look for silence).
        let chan = channel::ChannelId::new(false, channel::KIND_SESSION, ordinal);
        send_wire(&mut server, &mut fragmenter, chan, SESSION_WIRE_DATA, b"ok");
        // Drain until quiet: after the confirmation reaches the daemon, no
        // further OPEN should arrive for a full second.
        let quiet_from = util::now_ms() + 1_500;
        let mut last_open = 0u64;
        while util::now_ms() < quiet_from + 1_000 {
            match server.recv() {
                Ok(Some(payload)) => {
                    if let Ok(frag) = sync::Fragment::from_bytes(&payload) {
                        if let Some(assembled) = assembly.add(frag) {
                            if let Some((c, m)) = channel::open_any_instruction(true, &assembled) {
                                if c.ordinal() == ordinal
                                    && m.first() == Some(&SESSION_WIRE_OPEN)
                                {
                                    last_open = util::now_ms();
                                }
                            }
                        }
                    }
                }
                _ => std::thread::sleep(std::time::Duration::from_millis(10)),
            }
        }
        assert!(
            last_open < quiet_from,
            "OPEN retransmits must stop after confirmation (last at {last_open}, quiet from {quiet_from})"
        );
        drop(ipc);
        daemon.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn mux_sessions_gate_is_default_on_with_off_switch() {
        // Promoted 2026-09-03: the M2 gate takes the shared default-on
        // off-switch shape (`POSH_MUX`'s contract), no longer the opt-IN
        // truthy shape (no env mutation: the predicate is pinned directly).
        // Unset, empty, an explicit truthy, and unrecognized values are ON;
        // only the off spellings disable.
        for v in [None, Some(""), Some("1"), Some("true"), Some("on"), Some("yes"), Some("2")] {
            assert!(
                util::parse_default_on_gate(v),
                "{v:?} must keep mux sessions on"
            );
        }
        for v in ["0", "false", "off", "no", " OFF "] {
            assert!(
                !util::parse_default_on_gate(Some(v)),
                "{v:?} must switch mux sessions off"
            );
        }
    }

    #[test]
    fn open_session_grants_and_transports_frames() {
        let dir = temp_base();
        let (daemon, mut server) = start_inprocess_daemon(&dir, "m2t", 1_000, (63630, 63639));
        let mut spawn = |_: &str| -> Result<MuxSpawn> { panic!("daemon is live") };
        let handle = ensure_mux_conn(&dir, "m2t", &mut spawn, std::time::Duration::from_secs(8))
        .unwrap();
        let mut t = handle.open_session("box:t").unwrap();
        // The wire OPEN reaches the remote; a frame comes back through the
        // transport with its body intact.
        let mut assembly = sync::FragmentAssembly::new();
        let mut fragmenter = sync::Fragmenter::new();
        let (chan, m) = recv_wire_until(&mut server, &mut assembly, |c, m| {
            c.kind() == channel::KIND_SESSION
                && c != channel::SESSION_CHANNEL
                && m.first() == Some(&SESSION_WIRE_OPEN)
        });
        assert_eq!(&m[1..], b"box:t");
        send_wire(&mut server, &mut fragmenter, chan, SESSION_WIRE_DATA, b"frame-bytes");
        let deadline = util::now_ms() + 8_000;
        let ev = loop {
            assert!(util::now_ms() < deadline, "transport never surfaced the frame");
            if let Some(ev) = t.next_event() {
                break ev;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        assert_eq!(ev, MuxSessionEvent::Frame(b"frame-bytes".to_vec()));
        // A client message relays out as channel DATA.
        t.send_msg(b"client-message");
        let (_, m) = recv_wire_until(&mut server, &mut assembly, |c, m| {
            c == chan && m.first() == Some(&SESSION_WIRE_DATA) && &m[1..] == b"client-message"
        });
        assert_eq!(&m[1..], b"client-message");
        // Dropping the transport (the IPC conn) owes the wire a CLOSE.
        drop(t);
        recv_wire_until(&mut server, &mut assembly, |c, m| {
            c == chan && m.first() == Some(&SESSION_WIRE_CLOSE)
        });
        daemon.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn open_session_refusal_is_an_error() {
        let dir = temp_base();
        let (daemon, _server) = start_inprocess_daemon(&dir, "m2full", 1_000, (63640, 63649));
        let path = mux_socket_path_in(&dir, "m2full");
        // Fill the local table (MAX_LOCAL_SESSION_CHANNELS) with raw opens…
        let mut held = Vec::new();
        for i in 0..MAX_LOCAL_SESSION_CHANNELS {
            let (s, _ord) = ipc_open_session(&path, format!("box:{i}").as_bytes());
            held.push(s);
        }
        // …then the 17th, through the real client half, must Err — the
        // fallback cue.
        let mut spawn = |_: &str| -> Result<MuxSpawn> { panic!("daemon is live") };
        let handle = ensure_mux_conn(&dir, "m2full", &mut spawn, std::time::Duration::from_secs(8))
        .unwrap();
        let err = match handle.open_session("box:overflow") {
            Ok(_) => panic!("a full table must refuse"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("refused"), "got: {err}");
        drop(held);
        daemon.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The M2 end-to-end, all four components REAL and in-process: two
    /// `MuxSessionTransport`s → the mux daemon (`mux_loop`) → one loopback
    /// AEAD-UDP connection → the channel-table peer (`mux_peer_loop`) →
    /// per-channel fake daemons whose reply frames carry disjoint
    /// frame-number ranges, so delivery AND isolation are asserted through
    /// the whole chain. An agent round-trip rides the SAME connection
    /// (agent bulk + sessions coexisting), and killing one transport leaves
    /// the other fully live — the design doc's promotion-criteria shape,
    /// minus only the real-binary/real-ssh-agent staging that promotion
    /// itself will run.
    #[test]
    fn m2_two_transports_share_one_connection_and_survive_peer_loss() {
        use std::io::{Read, Write};
        use std::os::fd::AsRawFd as _;

        const REQUEST: &[u8] = b"AGENT-REQUEST-PING";
        const REPLY: &[u8] = b"AGENT-REPLY-PONG";

        let local_base = temp_base();
        let remote_base = temp_base();

        // Fake local ssh-agent behind the mux daemon's proxy.
        let agent_sock = local_base.join("fake-agent.sock");
        let agent_listener = UnixListener::bind(&agent_sock).unwrap();
        let agent_thread = std::thread::spawn(move || {
            if let Ok((mut s, _)) = agent_listener.accept() {
                let mut buf = vec![0u8; REQUEST.len()];
                if s.read_exact(&mut buf).is_ok() {
                    assert_eq!(buf, REQUEST);
                    let _ = s.write_all(REPLY);
                }
            }
        });

        // The remote peer: real mux_peer_loop; each opened target gets a
        // fake daemon thread that answers every Tag::Input with a frame in
        // its own frame-number range (a=100+, b=200+).
        let ukey = crate::remote::crypto::Key::random();
        let (server_conn, port) = Connection::server((63650, 63659), &ukey, Family::Inet).unwrap();
        let endpoint =
            crate::remote::agent::AgentEndpoint::new_mux(&remote_base, "m2e2e").unwrap();
        let well_known = endpoint.sock_path().to_path_buf();
        let peer = std::thread::spawn(move || {
            let mut connector = |target: &str| {
                let (peer_side, daemon_side) = UnixStream::pair().unwrap();
                peer_side.set_nonblocking(true).unwrap();
                let base = if target.ends_with("/a") { 100u64 } else { 200u64 };
                std::thread::spawn(move || {
                    let mut buf = crate::session::ipc::FrameBuffer::new();
                    let mut inputs = 0u64;
                    daemon_side
                        .set_read_timeout(Some(std::time::Duration::from_millis(50)))
                        .ok();
                    let deadline = util::now_ms() + 15_000;
                    while util::now_ms() < deadline {
                        let _ = buf.read_from(daemon_side.as_raw_fd());
                        let mut wrote = false;
                        while let Ok(Some(rec)) = buf.next() {
                            match rec.tag {
                                crate::session::ipc::Tag::Input => {
                                    inputs += 1;
                                    let frame = sync::ServerFrame {
                                        flags: 0,
                                        caps: crate::remote::caps::own_table(&[]),
                                        frame_num: base + inputs,
                                        input_ack: 0,
                                        echo_ack: 0,
                                        body: sync::FrameBody::Empty,
                                    };
                                    let mut out = Vec::new();
                                    crate::session::ipc::append_frame(
                                        &mut out,
                                        crate::session::ipc::Tag::Frame,
                                        &frame.encode(),
                                    );
                                    if (&daemon_side).write_all(&out).is_err() {
                                        return;
                                    }
                                    wrote = true;
                                }
                                crate::session::ipc::Tag::Detach => return,
                                _ => {}
                            }
                        }
                        if !wrote {
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                    }
                });
                Ok(peer_side)
            };
            crate::remote::server::mux_peer_loop(
                server_conn,
                endpoint,
                6_000,
                crate::remote::agent::AGENT_PEER_ACTIVE,
                &mut connector,
            );
        });

        // The local mux daemon: real mux_loop over the loopback connection.
        let dir = local_base.clone();
        let listener = UnixListener::bind(mux_socket_path_in(&dir, "m2e2e")).unwrap();
        let addr = format!("127.0.0.1:{port}").parse().unwrap();
        let daemon_conn = Connection::client(addr, &ukey).unwrap();
        let agent_path = agent_sock.clone();
        let daemon = std::thread::spawn(move || {
            mux_loop(
                listener,
                daemon_conn,
                Some(&agent_path),
                1_000,
                "m2e2e",
                &mut || panic!("this test never reconnects"),
                WireLiveness::default(),
            )
        });

        // Two invocations through the real client half.
        let mut spawn = |_: &str| -> Result<MuxSpawn> { panic!("daemon is live") };
        let timeout = std::time::Duration::from_secs(10);
        let h_a = ensure_mux_conn(&dir, "m2e2e", &mut spawn, timeout).unwrap();
        let mut t_a = h_a.open_session("default/a").unwrap();
        let h_b = ensure_mux_conn(&dir, "m2e2e", &mut spawn, timeout).unwrap();
        let mut t_b = h_b.open_session("default/b").unwrap();

        let msg = |input: &[u8], acked: u64| {
            sync::ClientMessage {
                flags: 0,
                caps: crate::remote::caps::own_table(&[]),
                acked_frame: acked,
                rows: 24,
                cols: 80,
                input_base: 0,
                input: input.to_vec(),
            }
            .encode()
        };
        // Skips confirmation/ack empties (frame_num 0) and held-frame
        // retransmissions below `min` — cumulative acks make re-sends of an
        // already-seen number legal, never a test signal.
        let next_frame = |t: &mut MuxSessionTransport, min: u64| -> sync::ServerFrame {
            let deadline = util::now_ms() + 10_000;
            loop {
                assert!(util::now_ms() < deadline, "frame never arrived");
                match t.next_event() {
                    Some(MuxSessionEvent::Frame(b)) => {
                        let f = sync::ServerFrame::decode(&b).unwrap();
                        if f.frame_num >= min {
                            return f;
                        }
                    }
                    Some(MuxSessionEvent::Closed(p)) => {
                        panic!("channel closed unexpectedly: {p:?}")
                    }
                    Some(MuxSessionEvent::Switched(t)) => panic!("unexpected re-home to {t}"),
                    None => std::thread::sleep(std::time::Duration::from_millis(5)),
                }
            }
        };

        t_a.send_msg(&msg(b"ping-a", 0));
        t_b.send_msg(&msg(b"ping-b", 0));
        let f_a = next_frame(&mut t_a, 1);
        let f_b = next_frame(&mut t_b, 1);
        assert_eq!(f_a.frame_num, 101, "A's frame from A's daemon, nothing else");
        assert_eq!(f_b.frame_num, 201, "B's frame from B's daemon, nothing else");

        // Agent bulk on the SAME connection: consumer → remote endpoint →
        // agent channel → mux daemon's proxy → fake local agent → back.
        let mut served = UnixStream::connect(&well_known).unwrap();
        served
            .set_read_timeout(Some(std::time::Duration::from_secs(8)))
            .unwrap();
        served.write_all(REQUEST).unwrap();
        let mut reply = vec![0u8; REPLY.len()];
        served
            .read_exact(&mut reply)
            .expect("agent service rides the shared connection");
        assert_eq!(reply, REPLY);

        // Kill A: B is untouched — another round-trip proves it. The message
        // acks 201 so the peer releases its held frame instead of
        // retransmitting it over the fresh one.
        drop(t_a);
        t_b.send_msg(&msg(b"ping-b-again", 201));
        let f_b2 = next_frame(&mut t_b, 202);
        assert_eq!(f_b2.frame_num, 202, "B keeps its daemon after A's death");

        drop(t_b);
        drop(served);
        agent_thread.join().unwrap();
        daemon.join().unwrap();
        peer.join().unwrap();
        std::fs::remove_dir_all(&local_base).ok();
        std::fs::remove_dir_all(&remote_base).ok();
    }

    /// The forward-compat contract behind "the hop needs no
    /// `MUX_PROTO_STAMP` bump": a build that does not know a tag SKIPS it
    /// and keeps parsing. Tag 11 is `SessionSwitched` in THIS build; a build
    /// that predates it saw `from_u8(11) == None` and took exactly the skip
    /// path tag 17 takes here, so adding the verb is additive rather than a
    /// generation change. Pinned for the tag itself rather than inherited
    /// from the generic unknown-tag test. The FDR 0023 forward verbs (12 to
    /// 14) and the FDR 0014 keep verbs (15, 16) were added the same way and
    /// rest on the same contract; what a
    /// client then sees from a daemon that skips `ForwardAdd` is pinned by
    /// `forward_e2e::an_endpoint_too_old_to_forward_is_named_not_waited_on`.
    #[test]
    fn the_switched_tag_is_additive_and_an_unknown_one_is_still_skipped() {
        assert_eq!(MuxTag::from_u8(11), Some(MuxTag::SessionSwitched));
        assert_eq!(MuxTag::from_u8(12), Some(MuxTag::ForwardAdd));
        assert_eq!(MuxTag::from_u8(13), Some(MuxTag::ForwardAck));
        assert_eq!(MuxTag::from_u8(14), Some(MuxTag::ForwardNotice));
        assert_eq!(MuxTag::from_u8(15), Some(MuxTag::Keep));
        assert_eq!(MuxTag::from_u8(16), Some(MuxTag::KeepAck));
        assert_eq!(MuxTag::from_u8(17), None, "the next tag is still unassigned");
        let mut buf = MuxFrameBuffer::default();
        buf.feed(&encode_mux_frame(
            MuxTag::SessionFrame,
            &encode_session_frame(7, b"before"),
        ));
        // A SessionSwitched frame between two frames a predating build DOES
        // know: it skips the middle one and parses both neighbours.
        buf.feed(&encode_mux_frame(MuxTag::SessionSwitched, b"default/y"));
        buf.feed(&[17, 2, 0, 0, 0, 1, 2]); // an unassigned tag
        buf.feed(&encode_mux_frame(
            MuxTag::SessionFrame,
            &encode_session_frame(7, b"after"),
        ));
        let first = buf.next().unwrap().unwrap();
        assert_eq!(first.tag, MuxTag::SessionFrame);
        let switched = buf.next().unwrap().unwrap();
        assert_eq!(switched.tag, MuxTag::SessionSwitched);
        assert_eq!(switched.payload, b"default/y");
        let last = buf.next().unwrap().unwrap();
        assert_eq!(last.tag, MuxTag::SessionFrame, "the unassigned tag was skipped");
        assert_eq!(decode_session_frame(&last.payload).unwrap().1, b"after");
        assert_eq!(buf.next().unwrap(), None);
    }

    /// The FDR 0012 re-home does TWO things at the daemon, and this pins
    /// both — the second is the one that is easy to tidy away.
    ///
    /// 1. It FORWARDS the new target to the client, which is what lets a
    ///    roaming viewport record where it now is (defect B: without this
    ///    the client's `current` froze at whatever it attached to, because
    ///    `SESSION_WIRE_SWITCH` never crossed the IPC boundary).
    /// 2. It keeps updating `sess.target`, so a LATER wire reconnect
    ///    re-drives the OPEN with the SWITCHED session rather than the
    ///    original (posh#162). Dropping that in favour of the forward would
    ///    be silent until someone's link actually dropped, which is why the
    ///    reconnect half is asserted here and not left to inspection.
    #[test]
    fn a_switch_reaches_the_client_and_survives_a_wire_reconnect() {
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::sync::Arc;

        let dir = temp_base();
        // Peer 1 serves the open, then the switch, then goes silent so the
        // compressed-liveness probe condemns the wire. Peer 2 receives the
        // re-driven OPEN.
        let ukey1 = crate::remote::crypto::Key::random();
        let (mut server1, port1) = Connection::server((63660, 63669), &ukey1, Family::Inet).unwrap();
        let ukey2 = crate::remote::crypto::Key::random();
        let (mut server2, port2) = Connection::server((63660, 63669), &ukey2, Family::Inet).unwrap();

        let listener = UnixListener::bind(mux_socket_path_in(&dir, "switched")).unwrap();
        let agent_sock = dir.join("no-agent.sock");
        let addr1 = format!("127.0.0.1:{port1}").parse().unwrap();
        let daemon_conn = Connection::client(addr1, &ukey1).unwrap();
        let attempts = Arc::new(AtomicU32::new(0));
        let daemon = {
            let attempts = Arc::clone(&attempts);
            let agent_sock = agent_sock.clone();
            std::thread::spawn(move || {
                let addr2 = format!("127.0.0.1:{port2}").parse().unwrap();
                mux_loop(
                    listener,
                    daemon_conn,
                    Some(&agent_sock),
                    2_000,
                    "switched",
                    &mut || {
                        attempts.fetch_add(1, Ordering::Relaxed);
                        Connection::client(addr2, &ukey2)
                    },
                    WireLiveness::with_thresholds(1_000, 1_000),
                )
            })
        };

        let mut spawn = |_: &str| -> Result<MuxSpawn> { panic!("daemon is live") };
        let timeout = std::time::Duration::from_secs(8);
        let h = ensure_mux_conn(&dir, "switched", &mut spawn, timeout).unwrap();
        let mut t = h.open_session("default/x").unwrap();

        let mut assembly = sync::FragmentAssembly::new();
        let mut frag = sync::Fragmenter::new();
        let (chan, m) = recv_wire_until(&mut server1, &mut assembly, |c, m| {
            c.kind() == channel::KIND_SESSION
                && c != channel::SESSION_CHANNEL
                && m.first() == Some(&SESSION_WIRE_OPEN)
        });
        assert!(
            String::from_utf8_lossy(&m[1..]).starts_with("default/x"),
            "the first open names the original target"
        );
        // Establish, then re-home the channel onto `default/y`.
        send_wire(&mut server1, &mut frag, chan, SESSION_WIRE_DATA, b"frame-bytes");
        send_wire(&mut server1, &mut frag, chan, SESSION_WIRE_SWITCH, b"default/y");

        // (1) The CLIENT learns the new target — the hop defect B needed.
        let deadline = util::now_ms() + 8_000;
        let switched = loop {
            assert!(util::now_ms() < deadline, "the switch never reached the client");
            match t.next_event() {
                Some(MuxSessionEvent::Switched(target)) => break target,
                Some(MuxSessionEvent::Closed(p)) => panic!("channel closed: {p:?}"),
                _ => std::thread::sleep(std::time::Duration::from_millis(5)),
            }
        };
        assert_eq!(switched, "default/y", "the client is told where it now is");

        // (2) Peer 1 is silent from here; the verdict fires and the daemon
        // re-drives the OPEN on the fresh wire — with the SWITCHED target.
        let (_, reopen) = recv_wire_until(&mut server2, &mut assembly, |c, m| {
            c.kind() == channel::KIND_SESSION
                && c != channel::SESSION_CHANNEL
                && m.first() == Some(&SESSION_WIRE_OPEN)
        });
        assert!(
            String::from_utf8_lossy(&reopen[1..]).starts_with("default/y"),
            "the reconnect must re-open the SWITCHED session, not the original: {:?}",
            String::from_utf8_lossy(&reopen[1..])
        );
        assert!(attempts.load(Ordering::Relaxed) >= 1, "the wire was re-established");

        // Dropping the transport releases the session ref; the linger then
        // expires and the loop exits.
        drop(t);
        daemon.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A riding M2 session channel SURVIVES a mux-wire death+reconnect: on
    /// the dead-wire verdict the daemon RETAINS the channel (does not tear it
    /// down, sends the client no close), re-drives its OPEN on the fresh wire,
    /// and reattaches — the client transport receives its frame from the
    /// SECOND peer having NEVER seen a `Closed`. The pre-fix code synthesized
    /// a per-session close on the verdict, so `next_frame` (which panics on
    /// `Closed`) is the before/after guard, and `session_channels=1` after the
    /// swap proves the retention directly. Peer 1 is a silent server (the wire
    /// simply dies); peer 2 is a real `mux_peer_loop` reached via the
    /// reconnect closure, serving the re-driven open + the queued keystroke.
    #[test]
    fn a_riding_session_survives_the_wire_death_and_reattaches() {
        use std::io::Write;
        use std::os::fd::AsRawFd as _;
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::sync::Arc;

        let local_base = temp_base();
        let remote_base = temp_base();

        // Peer 1: a silent server. The daemon's wire connects to it but it
        // never answers, so the compressed-liveness probe condemns the wire.
        let ukey1 = crate::remote::crypto::Key::random();
        let (_server1, port1) = Connection::server((63670, 63679), &ukey1, Family::Inet).unwrap();

        // Peer 2: a real mux_peer_loop. Its fake per-target daemon answers
        // every Tag::Input with a frame in the 300+ range, so a frame from
        // peer 2 is unmistakably post-reattach.
        let ukey2 = crate::remote::crypto::Key::random();
        let (server2, port2) = Connection::server((63670, 63679), &ukey2, Family::Inet).unwrap();
        let endpoint2 = crate::remote::agent::AgentEndpoint::new_mux(&remote_base, "reattach").unwrap();
        let peer2 = std::thread::spawn(move || {
            let mut connector = |_target: &str| {
                let (peer_side, daemon_side) = UnixStream::pair().unwrap();
                peer_side.set_nonblocking(true).unwrap();
                std::thread::spawn(move || {
                    let mut buf = crate::session::ipc::FrameBuffer::new();
                    let mut inputs = 0u64;
                    daemon_side
                        .set_read_timeout(Some(std::time::Duration::from_millis(50)))
                        .ok();
                    let deadline = util::now_ms() + 20_000;
                    while util::now_ms() < deadline {
                        let _ = buf.read_from(daemon_side.as_raw_fd());
                        let mut wrote = false;
                        while let Ok(Some(rec)) = buf.next() {
                            match rec.tag {
                                crate::session::ipc::Tag::Input => {
                                    inputs += 1;
                                    let frame = sync::ServerFrame {
                                        flags: 0,
                                        caps: crate::remote::caps::own_table(&[]),
                                        frame_num: 300 + inputs,
                                        input_ack: 0,
                                        echo_ack: 0,
                                        body: sync::FrameBody::Empty,
                                    };
                                    let mut out = Vec::new();
                                    crate::session::ipc::append_frame(
                                        &mut out,
                                        crate::session::ipc::Tag::Frame,
                                        &frame.encode(),
                                    );
                                    if (&daemon_side).write_all(&out).is_err() {
                                        return;
                                    }
                                    wrote = true;
                                }
                                crate::session::ipc::Tag::Detach => return,
                                _ => {}
                            }
                        }
                        if !wrote {
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                    }
                });
                Ok(peer_side)
            };
            // Generous peer timeout: the daemon only reaches peer 2 ~2 s after
            // the verdict (immediate attempt 0 fails, backoff(1) = 2 s), so
            // peer 2 must outlive the idle pre-connect window.
            crate::remote::server::mux_peer_loop(
                server2,
                endpoint2,
                30_000,
                crate::remote::agent::AGENT_PEER_ACTIVE,
                &mut connector,
            );
        });

        // The local mux daemon: compressed liveness so the silent peer 1 is
        // condemned in ~2 s, and a reconnect closure that fails once (the
        // backoff path) then swaps to peer 2.
        let dir = local_base.clone();
        let listener = UnixListener::bind(mux_socket_path_in(&dir, "reattach")).unwrap();
        let agent_sock = dir.join("no-agent.sock");
        let addr1 = format!("127.0.0.1:{port1}").parse().unwrap();
        let daemon_conn = Connection::client(addr1, &ukey1).unwrap();
        let attempts = Arc::new(AtomicU32::new(0));
        let daemon = {
            let attempts = Arc::clone(&attempts);
            let agent_sock = agent_sock.clone();
            std::thread::spawn(move || {
                let addr2 = format!("127.0.0.1:{port2}").parse().unwrap();
                mux_loop(
                    listener,
                    daemon_conn,
                    Some(&agent_sock),
                    2_000,
                    "reattach",
                    &mut || {
                        if attempts.fetch_add(1, Ordering::Relaxed) == 0 {
                            return Err(util::Error::from("first attempt refused"));
                        }
                        Connection::client(addr2, &ukey2)
                    },
                    WireLiveness::with_thresholds(1_000, 1_000),
                )
            })
        };

        // Open one session through the real client half and queue a keystroke
        // (it rides on reattach), all before the ~2 s verdict. The open is an
        // IPC-only grant, so it returns without the wire ever serving it —
        // `established()` is false until a frame lands.
        let mut spawn = |_: &str| -> Result<MuxSpawn> { panic!("daemon is live") };
        let timeout = std::time::Duration::from_secs(8);
        let h = ensure_mux_conn(&dir, "reattach", &mut spawn, timeout).unwrap();
        let mut t = h.open_session("default/x").unwrap();
        assert!(!t.established(), "no frame yet: peer 1 never served the open");
        let input = sync::ClientMessage {
            flags: 0,
            caps: crate::remote::caps::own_table(&[]),
            acked_frame: 0,
            rows: 24,
            cols: 80,
            input_base: 0,
            input: b"x".to_vec(),
        }
        .encode();
        t.send_msg(&input);

        // The wire dies (silent peer 1); the daemon RETAINS the session and
        // reconnects to peer 2, which serves the re-driven open + the queued
        // keystroke. The client transport receives frame 301 having NEVER seen
        // a Closed — next_frame panics on Closed, so this is the before/after
        // guard against the pre-fix per-session teardown.
        let next_frame = |t: &mut MuxSessionTransport, min: u64| -> sync::ServerFrame {
            let deadline = util::now_ms() + 15_000;
            loop {
                assert!(util::now_ms() < deadline, "reattached frame never arrived");
                match t.next_event() {
                    Some(MuxSessionEvent::Frame(b)) => {
                        let f = sync::ServerFrame::decode(&b).unwrap();
                        if f.frame_num >= min {
                            return f;
                        }
                    }
                    Some(MuxSessionEvent::Closed(p)) => {
                        panic!("the client was sent a close across the wire reconnect: {p:?}")
                    }
                    Some(MuxSessionEvent::Switched(t)) => panic!("unexpected re-home to {t}"),
                    None => std::thread::sleep(std::time::Duration::from_millis(5)),
                }
            }
        };
        let f = next_frame(&mut t, 300);
        assert_eq!(
            f.frame_num, 301,
            "the retained session reattached to peer 2 and delivered its frame"
        );
        assert!(t.established(), "the reattached session is now established");
        assert_eq!(
            attempts.load(Ordering::Relaxed),
            2,
            "one refused establish, then the successful swap to peer 2"
        );

        // The daemon still holds the channel — retention across the verdict,
        // not a client re-open (session_channels would read 0 on the old code
        // once the verdict tore the session down).
        let mut obs = ipc_observer(&mux_socket_path_in(&dir, "reattach"));
        wait_status_contains(&mut obs, "session_channels=1 ");

        // posh#211's untested theory: a NEW session opened after the wire
        // was rebuilt goes unanswered (the recorded endpoint was connected,
        // cuts=1, session_channels=0). Open a second window on the same
        // endpoint now, on the reconnected wire, and expect its first frame.
        let h2 = ensure_mux_conn(&dir, "reattach", &mut spawn, timeout).unwrap();
        let mut t2 = h2.open_session("default/y").unwrap();
        t2.send_msg(&input);
        let f2 = next_frame(&mut t2, 300);
        assert_eq!(f2.frame_num, 301, "a session opened after the reconnect is answered");
        wait_status_contains(&mut obs, "session_channels=2 ");
        drop(t2);

        drop(obs);
        drop(t);
        daemon.join().unwrap();
        peer2.join().unwrap();
        std::fs::remove_dir_all(&local_base).ok();
        std::fs::remove_dir_all(&remote_base).ok();
    }

    /// posh#196 reconnect path: after a mux wire death + reconnect to a fresh
    /// remote endpoint, does AGENT forwarding still work? The session channel
    /// self-heals (posh#162); this asserts the agent channel does too. A session
    /// open holds the ref and drives the reconnect (peer 1 silent → peer 2);
    /// once reattached, a consumer dials peer 2's agent/sock and its request must
    /// round-trip through the mux daemon's proxy to a fake LOCAL agent behind the
    /// client. If the reconnect's agent-state discard (`proxy.close_all()` +
    /// `agent_mux = new_client()` with no re-establish) breaks post-reconnect
    /// agent service, this fails — the wedge.
    #[test]
    fn agent_forwarding_recovers_after_a_mux_wire_reconnect() {
        use std::io::{Read, Write};
        use std::os::fd::AsRawFd as _;
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
        use std::sync::Arc;

        const REQUEST: &[u8] = b"AGENT-REQ-196";
        const REPLY: &[u8] = b"AGENT-REP-196";

        let local_base = temp_base();
        let remote_base = temp_base();

        // Fake LOCAL ssh-agent behind the mux daemon's proxy: the daemon dials
        // this (its `agent_sock` source) to serve inbound agent channels.
        let agent_sock = local_base.join("fake-agent.sock");
        let agent_done = Arc::new(AtomicBool::new(false));
        let agent_listener = UnixListener::bind(&agent_sock).unwrap();
        agent_listener.set_nonblocking(true).unwrap();
        let agent_thread = {
            let agent_done = agent_done.clone();
            std::thread::spawn(move || {
                while !agent_done.load(Ordering::Relaxed) {
                    match agent_listener.accept() {
                        Ok((mut s, _)) => {
                            s.set_read_timeout(Some(std::time::Duration::from_secs(2))).ok();
                            let mut buf = vec![0u8; REQUEST.len()];
                            if s.read_exact(&mut buf).is_ok() {
                                let _ = s.write_all(REPLY);
                            }
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            })
        };

        // Peer 1: silent — condemned by the compressed liveness probe.
        let ukey1 = crate::remote::crypto::Key::random();
        let (_server1, port1) = Connection::server((63790, 63799), &ukey1, Family::Inet).unwrap();

        // Peer 2: a real mux_peer_loop with an AgentEndpoint. Its session
        // connector is a fake daemon (frames 300+, proving post-reattach); its
        // endpoint serves the agent channel toward the reconnected client.
        let ukey2 = crate::remote::crypto::Key::random();
        let (server2, port2) = Connection::server((63790, 63799), &ukey2, Family::Inet).unwrap();
        let endpoint2 = crate::remote::agent::AgentEndpoint::new_mux(&remote_base, "ag196").unwrap();
        let remote_agent_sock = endpoint2.sock_path().to_path_buf();
        let peer2 = std::thread::spawn(move || {
            let mut connector = |_target: &str| {
                let (peer_side, daemon_side) = UnixStream::pair().unwrap();
                peer_side.set_nonblocking(true).unwrap();
                std::thread::spawn(move || {
                    let mut buf = crate::session::ipc::FrameBuffer::new();
                    let mut inputs = 0u64;
                    daemon_side
                        .set_read_timeout(Some(std::time::Duration::from_millis(50)))
                        .ok();
                    let deadline = util::now_ms() + 25_000;
                    while util::now_ms() < deadline {
                        let _ = buf.read_from(daemon_side.as_raw_fd());
                        let mut wrote = false;
                        while let Ok(Some(rec)) = buf.next() {
                            match rec.tag {
                                crate::session::ipc::Tag::Input => {
                                    inputs += 1;
                                    let frame = sync::ServerFrame {
                                        flags: 0,
                                        caps: crate::remote::caps::own_table(&[]),
                                        frame_num: 300 + inputs,
                                        input_ack: 0,
                                        echo_ack: 0,
                                        body: sync::FrameBody::Empty,
                                    };
                                    let mut out = Vec::new();
                                    crate::session::ipc::append_frame(
                                        &mut out,
                                        crate::session::ipc::Tag::Frame,
                                        &frame.encode(),
                                    );
                                    if (&daemon_side).write_all(&out).is_err() {
                                        return;
                                    }
                                    wrote = true;
                                }
                                crate::session::ipc::Tag::Detach => return,
                                _ => {}
                            }
                        }
                        if !wrote {
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                    }
                });
                Ok(peer_side)
            };
            crate::remote::server::mux_peer_loop(
                server2,
                endpoint2,
                30_000,
                crate::remote::agent::AGENT_PEER_ACTIVE,
                &mut connector,
            );
        });

        // The local mux daemon: compressed liveness, reconnect fails once then
        // swaps to peer 2. Its proxy source is the fake local agent.
        let dir = local_base.clone();
        let listener = UnixListener::bind(mux_socket_path_in(&dir, "ag196")).unwrap();
        let addr1 = format!("127.0.0.1:{port1}").parse().unwrap();
        let daemon_conn = Connection::client(addr1, &ukey1).unwrap();
        let attempts = Arc::new(AtomicU32::new(0));
        let daemon = {
            let attempts = Arc::clone(&attempts);
            let agent_sock = agent_sock.clone();
            std::thread::spawn(move || {
                let addr2 = format!("127.0.0.1:{port2}").parse().unwrap();
                mux_loop(
                    listener,
                    daemon_conn,
                    Some(&agent_sock),
                    2_000,
                    "ag196",
                    &mut || {
                        if attempts.fetch_add(1, Ordering::Relaxed) == 0 {
                            return Err(util::Error::from("first attempt refused"));
                        }
                        Connection::client(addr2, &ukey2)
                    },
                    WireLiveness::with_thresholds(1_000, 1_000),
                )
            })
        };

        // Open a session (holds the ref, drives the reconnect) + a keystroke.
        let mut spawn = |_: &str| -> Result<MuxSpawn> { panic!("daemon is live") };
        let timeout = std::time::Duration::from_secs(8);
        let h = ensure_mux_conn(&dir, "ag196", &mut spawn, timeout).unwrap();
        let mut t = h.open_session("default/x").unwrap();
        let input = sync::ClientMessage {
            flags: 0,
            caps: crate::remote::caps::own_table(&[]),
            acked_frame: 0,
            rows: 24,
            cols: 80,
            input_base: 0,
            input: b"x".to_vec(),
        }
        .encode();
        t.send_msg(&input);

        // Wait for the reattach: a frame >= 300 from peer 2.
        let deadline = util::now_ms() + 15_000;
        loop {
            assert!(util::now_ms() < deadline, "session never reattached to peer 2");
            match t.next_event() {
                Some(MuxSessionEvent::Frame(b)) => {
                    if sync::ServerFrame::decode(&b).is_ok_and(|f| f.frame_num >= 300) {
                        break;
                    }
                }
                Some(MuxSessionEvent::Closed(p)) => panic!("session closed across reconnect: {p:?}"),
                Some(MuxSessionEvent::Switched(t)) => panic!("unexpected re-home to {t}"),
                None => std::thread::sleep(std::time::Duration::from_millis(5)),
            }
        }
        assert_eq!(attempts.load(Ordering::Relaxed), 2, "reconnected to peer 2");
        assert!(t.established(), "session reattached");

        // THE CHARACTERIZATION: after the reconnect, a consumer on peer 2's
        // agent/sock must round-trip a request through the daemon's proxy to the
        // fake local agent. Retry the connect (the channel/serviceability may be
        // mid-establish on the fresh wire).
        let deadline = util::now_ms() + 15_000;
        let mut got: Option<Vec<u8>> = None;
        while util::now_ms() < deadline {
            let Ok(mut consumer) = UnixStream::connect(&remote_agent_sock) else {
                std::thread::sleep(std::time::Duration::from_millis(50));
                continue;
            };
            consumer
                .set_read_timeout(Some(std::time::Duration::from_millis(1500)))
                .ok();
            if consumer.write_all(REQUEST).is_err() {
                std::thread::sleep(std::time::Duration::from_millis(50));
                continue;
            }
            let mut buf = vec![0u8; REPLY.len()];
            if consumer.read_exact(&mut buf).is_ok() {
                got = Some(buf);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }

        agent_done.store(true, Ordering::Relaxed);
        drop(t);
        daemon.join().unwrap();
        peer2.join().unwrap();
        let _ = agent_thread.join();
        std::fs::remove_dir_all(&local_base).ok();
        std::fs::remove_dir_all(&remote_base).ok();

        assert_eq!(
            got.as_deref(),
            Some(REPLY),
            "posh#196: agent forwarding must round-trip after a mux wire reconnect"
        );
    }

    #[test]
    fn split_dest_separates_the_optional_user() {
        assert_eq!(split_dest("example.com"), (None, "example.com"));
        assert_eq!(split_dest("me@example.com"), (Some("me"), "example.com"));
        // The LAST @ splits, ssh-style (matches bootstrap's fallback host).
        assert_eq!(split_dest("u@v@host"), (Some("u@v"), "host"));
        assert_eq!(split_dest("@host"), (None, "host"));
    }

    #[test]
    fn variant_key_appends_the_sanitized_stamp() {
        // The §6 mismatch path lands on `<key>.<ver>.sock`; the stamp's `/`
        // renders slug-safe so the variant stays a single path component.
        // Spelled out rather than derived from MUX_PROTO_STAMP on purpose:
        // this name lands in `mux/` and in `posh mux ls`, so a stamp bump
        // SHOULD fail here and make its socket-name consequence deliberate.
        assert_eq!(variant_key("example.com-4"), "example.com-4.mux2-1");
    }

    #[test]
    fn ensure_mux_spawns_hellos_refs_and_drop_auto_unrefs() {
        let dir = temp_base();
        let spawned = std::cell::Cell::new(0u32);
        let mut daemon = None;
        let mut server_hold = None;
        let mut spawn = |k: &str| {
            spawned.set(spawned.get() + 1);
            let (h, sc) = start_inprocess_daemon(&dir, k, 2_000, (63450, 63459));
            daemon = Some(h);
            server_hold = Some(sc);
            Ok(MuxSpawn::Spawned)
        };
        let timeout = std::time::Duration::from_secs(8);
        let local_source = dir.join("no-agent.sock");

        // Absent socket: exactly one spawn, then connect + hello + ref.
        let handle = ensure_mux_conn(&dir, "dest", &mut spawn, timeout).unwrap();
        assert_eq!(handle.key(), "dest");
        assert_eq!(handle.state(), MuxConnState::Connected);
        assert_eq!(
            handle.endpoint_source(),
            Some(local_source.as_path()),
            "the handle carries the endpoint's own agent source"
        );
        assert_eq!(spawned.get(), 1, "absent socket: exactly one spawn");

        let mut obs = ipc_observer(&mux_socket_path_in(&dir, "dest"));
        wait_status_contains(&mut obs, "refs=1 ");

        // A second invocation reuses the live daemon: no new spawn, 2nd ref.
        let handle2 = ensure_mux_conn(&dir, "dest", &mut spawn, timeout).unwrap();
        assert_eq!(spawned.get(), 1, "a live daemon is reused, never respawned");
        wait_status_contains(&mut obs, "refs=2 ");

        // Drop = auto-unref, one handle at a time, observable via MuxStatus.
        drop(handle2);
        wait_status_contains(&mut obs, "refs=1 ");
        drop(handle);
        wait_status_contains(&mut obs, "refs=0 ");

        drop(obs);
        daemon.take().unwrap().join().unwrap(); // the 2 s linger expiry exits
        drop(server_hold);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ensure_mux_retries_connect_after_losing_the_spawn_race() {
        let dir = temp_base();
        // The spawn seam reports AlreadyRunning (another spawner's bind won)
        // while the winner is still a beat away from `bind`: the client must
        // keep retrying within its bounded budget instead of failing on the
        // first refused connect.
        let mut pending = None;
        let mut spawn = |k: &str| {
            let dir = dir.clone();
            let k = k.to_string();
            pending = Some(std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(120));
                start_inprocess_daemon(&dir, &k, 1_000, (63460, 63469))
            }));
            Ok(MuxSpawn::AlreadyRunning)
        };
        let handle = ensure_mux_conn(&dir, "raced", &mut spawn, std::time::Duration::from_secs(8))
        .unwrap();
        assert_eq!(handle.key(), "raced");
        assert_eq!(handle.state(), MuxConnState::Connected);
        drop(handle);
        let (daemon, _server) = pending.take().unwrap().join().unwrap();
        daemon.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn spawned_daemon_that_dies_before_hello_falls_back_and_unlinks() {
        // The default-on interop shape (promotion, FDR 0014): against a
        // remote whose posh-server lacks the `agent` verb, run_daemon binds
        // the socket, its grandchild's ssh bootstrap fails, and the error
        // path unlinks the socket and exits without ever answering a hello.
        // The spawner must surface an ensure error (=> apply_mux_gate falls
        // back to per-connection forwarding) and leave NO socket behind, so
        // the next invocation re-attempts a spawn instead of hitting a
        // stale endpoint.
        let dir = temp_base();
        let path = mux_socket_path_in(&dir, "oldremote");
        let mut spawns = 0;
        let mut dying = None;
        let mut spawn = |_: &str| {
            spawns += 1;
            // Bind-then-die, mirroring run_daemon's bootstrap-failure exit:
            // accept the spawner's connect, close it unanswered, unlink.
            let listener = UnixListener::bind(&path).unwrap();
            let p = path.clone();
            dying = Some(std::thread::spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                drop(stream); // EOF before any HelloAck
                std::fs::remove_file(&p).ok();
            }));
            Ok(MuxSpawn::Spawned)
        };
        let err = match ensure_mux_conn(&dir, "oldremote", &mut spawn, std::time::Duration::from_secs(8)) {
            Ok(_) => panic!("a daemon that died before hello must be an error"),
            Err(e) => e,
        };
        // EOF ("closed while awaiting HelloAck") or ECONNRESET ("HelloAck
        // read: ...") depending on whether the hello bytes were still
        // unread at close — either way an explicit error, never a silent
        // success.
        assert!(
            err.to_string().contains("HelloAck"),
            "the dead endpoint is an explicit hello-phase error, got: {err}"
        );
        dying.take().unwrap().join().unwrap();
        assert!(!path.exists(), "the failed daemon's socket must be unlinked");

        // Recovery: with the socket gone, the next ensure re-spawns — a
        // healthy daemon this time — and succeeds.
        assert_eq!(spawns, 1, "the failed attempt spawned exactly once");
        let mut hold = None;
        let mut respawn = |k: &str| {
            hold = Some(start_inprocess_daemon(&dir, k, 1_000, (63480, 63489)));
            Ok(MuxSpawn::Spawned)
        };
        let handle = ensure_mux_conn(&dir, "oldremote", &mut respawn, std::time::Duration::from_secs(8))
        .unwrap();
        assert_eq!(handle.state(), MuxConnState::Connected);
        drop(handle);
        let (daemon, _server) = hold.take().unwrap();
        daemon.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn stamp_mismatch_starts_the_variant_endpoint() {
        use std::io::Write;
        let dir = temp_base();
        // A live OLD-generation daemon owns the base-key socket: it answers
        // hello with a foreign stamp and closes, exactly as process_ipc_conn
        // does on mismatch (answered, then rejected).
        let old = UnixListener::bind(mux_socket_path_in(&dir, "dest")).unwrap();
        let old_thread = std::thread::spawn(move || {
            let (mut s, _) = old.accept().unwrap();
            s.set_read_timeout(Some(std::time::Duration::from_secs(8))).unwrap();
            let frame = read_client_frame(&mut s);
            assert_eq!(frame.tag, MuxTag::Hello);
            let ack = MuxHelloAck {
                state: MuxConnState::Draining,
                stamp: "mux0/9".to_string(),
                key: "dest".to_string(),
                source: Some(PathBuf::from("/old/agent.sock")),
            };
            s.write_all(&encode_mux_frame(MuxTag::HelloAck, &ack.encode())).unwrap();
        });
        let mut spawned_keys = Vec::new();
        let mut hold = None;
        let mut spawn = |k: &str| {
            spawned_keys.push(k.to_string());
            hold = Some(start_inprocess_daemon(&dir, k, 1_000, (63470, 63479)));
            Ok(MuxSpawn::Spawned)
        };
        let handle = ensure_mux_conn(&dir, "dest", &mut spawn, std::time::Duration::from_secs(8))
        .unwrap();
        // §6: never negotiate down — the fresh endpoint lives on the variant
        // socket; the old one is left to drain.
        assert_eq!(spawned_keys, vec![variant_key("dest")], "only the variant spawns");
        assert_eq!(handle.key(), variant_key("dest"));
        assert_eq!(handle.state(), MuxConnState::Connected);
        let mut obs = ipc_observer(&mux_socket_path_in(&dir, &variant_key("dest")));
        wait_status_contains(&mut obs, "refs=1 ");
        old_thread.join().unwrap();
        drop(handle);
        drop(obs);
        let (daemon, _server) = hold.take().unwrap();
        daemon.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_handle_carries_the_endpoints_own_agent_source() {
        // Finding-3 seam: the daemon reports ITS resolved agent source in the
        // hello ack, and the handle carries that back verbatim — it is the
        // ONE route the fact travels now, feeding both the divergence warning
        // and the agent-export decision. Comparing it against what an
        // invocation resolved belongs to `source_warning`, tested purely
        // below; the ladder itself no longer takes a local source.
        let dir = temp_base();
        let daemon_source = dir.join("no-agent.sock"); // start_inprocess_daemon's
        let mut hold = None;
        let mut spawn = |k: &str| {
            hold = Some(start_inprocess_daemon(&dir, k, 1_000, (63430, 63439)));
            Ok(MuxSpawn::Spawned)
        };
        let timeout = std::time::Duration::from_secs(8);
        let handle = ensure_mux_conn(&dir, "src", &mut spawn, timeout).unwrap();
        assert_eq!(
            handle.endpoint_source(),
            Some(daemon_source.as_path()),
            "the handle carries the DAEMON's source, not the invocation's"
        );
        assert!(handle.forwards_agent());
        // An invocation that resolved a DIFFERENT source is warned; one that
        // resolved the daemon's own is not.
        assert!(source_warning("src", handle.endpoint_source(), Some(Path::new("/other.sock")))
            .is_some());
        assert_eq!(
            source_warning("src", handle.endpoint_source(), Some(&daemon_source)),
            None
        );
        drop(handle);
        let (daemon, _server) = hold.take().unwrap();
        daemon.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_session_only_endpoint_reports_no_agent_through_the_real_ladder() {
        // The M2-with-forwarding-off shape, end to end through the real
        // client half: a daemon spawned with no agent source acks `None`,
        // the handle says it forwards nothing, and its status one-liner
        // reads `agent=none` — which is what separates it from an agent
        // endpoint that merely has no live channel right now (both say
        // `channels=0`).
        // Zero linger: the daemon exits the instant the ref drops, so this
        // test adds no lingering poll thread to the suite's parallel load.
        // Not incidental — with a 1 s linger here, the timing-fragile
        // `remote::server::tests::escape_flag_spawns_and_tears_down_a_shell_overlay`
        // failed deterministically (posh#203, whose poll loop has no
        // wall-clock deadline). This keeps the suite green; the fix is #203's.
        let dir = temp_base();
        let mut hold = None;
        let mut spawn = |k: &str| {
            hold = Some(start_inprocess_session_only_daemon(
                &dir,
                k,
                0,
                (63450, 63459),
            ));
            Ok(MuxSpawn::Spawned)
        };
        let handle = ensure_mux_conn(
            &dir,
            "sessonly",
            &mut spawn,
            std::time::Duration::from_secs(8),
        )
        .unwrap();
        assert_eq!(
            handle.endpoint_source(),
            None,
            "a session-only endpoint reports no agent source"
        );
        assert!(!handle.forwards_agent());
        assert!(
            !session_agent_export(Some(&handle)),
            "a session born beside it must not be pointed at agent/sock"
        );
        // One status round-trip while the ref is held — no polling needed,
        // the field is on every line.
        let mut obs = ipc_observer(&mux_socket_path_in(&dir, "sessonly"));
        let line = ipc_status(&mut obs);
        assert!(
            line.contains("agent=none "),
            "a session-only endpoint must say so on its status line: {line:?}"
        );
        assert!(
            line.contains("channels=0 "),
            "and `channels=0` alone cannot say it: {line:?}"
        );
        // A LATER forwarding invocation joining this same endpoint is told
        // its agent will not forward here, rather than discovering it at the
        // first signing request.
        assert!(source_warning(
            "sessonly",
            handle.endpoint_source(),
            Some(Path::new("/run/user/1000/agent.sock"))
        )
        .is_some());
        drop(handle);
        drop(obs);
        let (daemon, _server) = hold.take().unwrap();
        daemon.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn source_warning_fires_only_where_the_invocation_loses_an_agent() {
        let ours = Path::new("/run/user/1000/agent.sock");
        let theirs = Path::new("/run/user/1000/other.sock");
        // A DIFFERENT source: the endpoint keeps its own, so say so.
        let differs = source_warning("box", Some(theirs), Some(ours)).expect("a warning");
        assert!(differs.contains("forwards /run/user/1000/other.sock"), "{differs}");
        assert!(differs.contains("resolved /run/user/1000/agent.sock"), "{differs}");
        // A session-only endpoint joined by a forwarding invocation: no agent
        // here at all, which is the newer silent-breakage shape.
        let none = source_warning("box", None, Some(ours)).expect("a warning");
        assert!(none.contains("sessions only"), "{none}");
        assert!(none.contains("/run/user/1000/agent.sock"), "{none}");
        // Agreement is silent, and so is an agent endpoint joined by an
        // invocation that wants no forwarding — it asked for nothing and
        // loses nothing, and warning would fire on every ordinary mix of
        // forwarding and --no-forward-agent attaches to one host.
        assert_eq!(source_warning("box", Some(ours), Some(ours)), None);
        assert_eq!(source_warning("box", Some(ours), None), None);
        assert_eq!(source_warning("box", None, None), None);
    }

    #[test]
    fn a_session_only_endpoint_never_exports_agent_sock_into_a_session() {
        // posh#161's export tells the session shell to use
        // <base>/agent/sock. A session-only endpoint answers every agent
        // OPEN with FAIL, so exporting its path would hand the shell a
        // socket that can never serve — an agent that looks hung rather
        // than absent. The decision keys on the endpoint FORWARDING an
        // agent, never on one merely existing.
        let forwarding = fake_handle();
        let session_only = fake_session_only_handle();
        assert!(forwarding.forwards_agent());
        assert!(!session_only.forwards_agent());
        assert!(session_agent_export(Some(&forwarding)));
        assert!(
            !session_agent_export(Some(&session_only)),
            "an endpoint that forwards nothing must not be exported into a session"
        );
        assert!(!session_agent_export(None), "no endpoint, no export");
        // And the bootstrap bytes follow: no AGENT_EXPORT env prefix.
        let mut opts = opts_with(None);
        opts.agent_export = session_agent_export(Some(&session_only));
        assert_eq!(
            crate::remote::sshwrap::remote_command(&opts, &[], &[]),
            "posh-server new",
            "a session-only endpoint leaves the bootstrap byte-identical to forwarding-off"
        );
    }

    #[test]
    fn zero_linger_daemon_accepts_the_first_ref_within_spawn_grace() {
        // POSH_MUX_PERSIST=0: the daemon must not exit before the spawner's
        // first ref can land — construction arms the spawn grace, not the
        // (zero) linger — and the ref is CONFIRMED (RefAck), not
        // fire-and-forgotten. The full connect+hello+ref ladder runs against
        // the REAL mux_loop; the unref then exits with no linger at all.
        let dir = temp_base();
        let mut hold = None;
        let mut spawn = |k: &str| {
            hold = Some(start_inprocess_daemon(&dir, k, 0, (63490, 63499)));
            Ok(MuxSpawn::Spawned)
        };
        let handle = ensure_mux_conn(&dir, "zero", &mut spawn, std::time::Duration::from_secs(8))
        .expect("a zero-linger daemon must accept its first ref");
        assert_eq!(handle.key(), "zero");
        assert_eq!(handle.state(), MuxConnState::Connected);
        // Dropping the only ref exits immediately: linger 0 governs the
        // post-unref window (the spawn grace does not extend it).
        drop(handle);
        let (daemon, _server) = hold.take().unwrap();
        daemon.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A fake endpoint that completes the hello and then closes WITHOUT
    /// acking the session ref — the daemon-died-pre-ack seam.
    fn fake_endpoint_closing_before_ref_ack(dir: &Path, key: &str) -> std::thread::JoinHandle<()> {
        use std::io::Write;
        let listener = UnixListener::bind(mux_socket_path_in(dir, key)).unwrap();
        let key = key.to_string();
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(std::time::Duration::from_secs(8))).unwrap();
            let frame = read_client_frame(&mut s);
            assert_eq!(frame.tag, MuxTag::Hello);
            let ack = MuxHelloAck {
                state: MuxConnState::Connected,
                stamp: MUX_PROTO_STAMP.to_string(),
                key,
                source: Some(PathBuf::from("/run/user/1000/agent.sock")),
            };
            s.write_all(&encode_mux_frame(MuxTag::HelloAck, &ack.encode())).unwrap();
            // Consume the SessionRef so the client's write SUCCEEDS (the
            // fire-and-forget trap), then exit without acking: the conn
            // closes with the ref unconfirmed.
            let frame = read_client_frame(&mut s);
            assert_eq!(frame.tag, MuxTag::SessionRef);
        })
    }

    #[test]
    fn unacked_session_ref_is_an_error_not_a_silent_success() {
        // The load-bearing finding-1 fix: claim_ref waits for the daemon's
        // RefAck; a daemon that dies between HelloAck and registering the
        // ref must yield Err — the signal apply_mux_gate's fallback keys on
        // — never a handle whose forwarding silently went nowhere.
        let dir = temp_base();
        let fake = fake_endpoint_closing_before_ref_ack(&dir, "dying");
        let mut spawn =
            |_: &str| -> Result<MuxSpawn> { panic!("socket exists; no spawn expected") };
        let got = ensure_mux_conn(&dir, "dying", &mut spawn, std::time::Duration::from_secs(2));
        assert!(
            got.is_err(),
            "an unconfirmed session ref must be an Err, not a silent handle"
        );
        fake.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn mux_gate_keeps_the_source_when_the_ref_is_never_acked() {
        // End-to-end through the real seam: the ensure failure from an
        // unacked ref reaches apply_mux_gate, whose fallback keeps the
        // per-connection agent source — forwarding is never silently lost.
        let dir = temp_base();
        let fake = fake_endpoint_closing_before_ref_ack(&dir, "gated");
        let source = PathBuf::from("/run/user/1000/agent.sock");
        let (agent_source, handle) = apply_mux_gate(true, Some(source.clone()), |_| {
            let mut spawn =
                |_: &str| -> Result<MuxSpawn> { panic!("socket exists; no spawn expected") };
            ensure_mux_conn(&dir, "gated", &mut spawn, std::time::Duration::from_secs(2))
        });
        assert_eq!(
            agent_source,
            Some(source),
            "the fallback must keep the per-connection source on an unacked ref"
        );
        assert!(handle.is_none());
        fake.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ensure_mux_conn_concurrent_cold_start_races_to_one_daemon() {
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::sync::{Arc, Barrier, Mutex};

        // The M1 E2E's two invocations are sequential; this pins the
        // genuinely CONCURRENT cold start — two invocations race on one
        // absent socket through the real spawn path (bind_or_probe deciding
        // the race exactly as run_daemon does, the winner running the real
        // mux_loop in-process): exactly one daemon is born, BOTH racers come
        // back with confirmed handles, and the endpoint holds both refs.
        let dir = Arc::new(temp_base());
        let spawned = Arc::new(AtomicU32::new(0));
        let daemon_hold = Arc::new(Mutex::new(Vec::new()));
        let barrier = Arc::new(Barrier::new(2));
        let mut racers = Vec::new();
        for _ in 0..2 {
            let dir = Arc::clone(&dir);
            let spawned = Arc::clone(&spawned);
            let daemon_hold = Arc::clone(&daemon_hold);
            let barrier = Arc::clone(&barrier);
            racers.push(std::thread::spawn(move || {
                let mut spawn = |k: &str| {
                    // run_daemon's bind seam: the bind winner BECOMES the
                    // daemon; a lost race defers to the live winner.
                    match bind_or_probe(&mux_socket_path_in(&dir, k))? {
                        MuxBind::ExistingDaemon => Ok(MuxSpawn::AlreadyRunning),
                        MuxBind::Bound(listener) => {
                            spawned.fetch_add(1, Ordering::SeqCst);
                            let ukey = crate::remote::crypto::Key::random();
                            let (server_conn, port) =
                                Connection::server((63440, 63449), &ukey, Family::Inet).unwrap();
                            let addr = format!("127.0.0.1:{port}").parse().unwrap();
                            let conn = Connection::client(addr, &ukey).unwrap();
                            let agent = dir.join("no-agent.sock");
                            let k = k.to_string();
                            let daemon = std::thread::spawn(move || {
                                mux_loop(
                                    listener,
                                    conn,
                                    Some(&agent),
                                    1_000,
                                    &k,
                                    &mut || panic!("this test never reconnects"),
                                    WireLiveness::default(),
                                )
                            });
                            daemon_hold.lock().unwrap().push((daemon, server_conn));
                            Ok(MuxSpawn::Spawned)
                        }
                    }
                };
                barrier.wait();
                ensure_mux_conn(&dir, "cold", &mut spawn, std::time::Duration::from_secs(8))
            }));
        }
        let handles: Vec<MuxHandle> = racers
            .into_iter()
            .map(|t| t.join().unwrap().expect("both racers get confirmed handles"))
            .collect();
        assert_eq!(spawned.load(Ordering::SeqCst), 1, "exactly one daemon is born");
        let mut obs = ipc_observer(&mux_socket_path_in(&dir, "cold"));
        wait_status_contains(&mut obs, "refs=2 ");
        drop(handles);
        drop(obs);
        let (daemon, _server) = {
            let mut holds = daemon_hold.lock().unwrap();
            let pair = holds.pop().unwrap();
            assert!(holds.is_empty(), "one daemon means one hold");
            pair
        };
        daemon.join().unwrap();
        std::fs::remove_dir_all(&*dir).ok();
    }

    // --- The invocation-seam gate (M1 Task 4.3): forwarding ownership. ---

    /// A MuxHandle over a dangling socketpair half, for gate tests that only
    /// care about ownership plumbing, not a live daemon.
    fn fake_handle() -> MuxHandle {
        let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
        MuxHandle {
            conn: a,
            buf: MuxFrameBuffer::default(),
            state: MuxConnState::Connected,
            key: "k".to_string(),
            endpoint_source: Some(PathBuf::from("/run/user/1000/agent.sock")),
        }
    }

    /// A handle on a SESSION-ONLY endpoint: it carries the M2 channel but
    /// forwards no agent, so nothing born beside it may be pointed at
    /// `agent/sock`.
    fn fake_session_only_handle() -> MuxHandle {
        MuxHandle {
            endpoint_source: None,
            ..fake_handle()
        }
    }

    /// SshOptions around a gate outcome, for pinning the bootstrap bytes.
    fn opts_with(agent_source: Option<PathBuf>) -> crate::remote::sshwrap::SshOptions {
        crate::remote::sshwrap::SshOptions {
            family: Family::Auto,
            port_range: None,
            agent_source,
            real_ssh_agent_forward: None,
            channels: false,
            connect_timeout_secs: None,
            control_path: None,
            agent_export: false,
        }
    }

    #[test]
    fn mux_bootstrap_ssh_argv_is_bounded_by_connect_timeout() {
        // The daemon's ssh bootstrap call shape: a hung destination must not
        // wedge the SHARED endpoint indefinitely, so the mux options carry
        // the bounded ConnectTimeout — pinned at the argv seam. posh#161:
        // an explicit real-ssh `-a` rides too (no sshd-forwarded competitor
        // in the remote endpoint's env).
        let opts = mux_ssh_options(Family::Auto, None);
        assert_eq!(
            crate::remote::sshwrap::ssh_args(&opts),
            vec!["-a", "-o", "ConnectTimeout=60"]
        );
        // Family still rides ahead of the agent flag and timeout, as in the
        // session path.
        let opts = mux_ssh_options(Family::Inet, Some("60000:61000".to_string()));
        assert_eq!(
            crate::remote::sshwrap::ssh_args(&opts),
            vec!["-4", "-a", "-o", "ConnectTimeout=60"]
        );
        assert!(opts.channels, "agent channels exist only enveloped");
        assert_eq!(opts.agent_source, None, "the agent verb IS forwarding; no -A");
        assert!(!opts.agent_export, "no session to export into");
        // A detached (re)establish never rides a shared master: a reconnect
        // usually follows a network change that may have stranded it.
        assert_eq!(opts.control_path, None);
    }

    /// posh#290: the bootstrap bound is 60 s unless POSH_MUX_CONNECT_TMOUT
    /// says otherwise; 0 passes none at all.
    #[test]
    fn mux_connect_timeout_env_defaults_to_60_and_0_means_none() {
        assert_eq!(mux_connect_timeout_secs_from(None), Some(60));
        assert_eq!(mux_connect_timeout_secs_from(Some("180")), Some(180));
        assert_eq!(mux_connect_timeout_secs_from(Some(" 30 ")), Some(30));
        assert_eq!(mux_connect_timeout_secs_from(Some("0")), None, "0: ssh's own timeout");
        assert_eq!(mux_connect_timeout_secs_from(Some("soon")), Some(60), "unparsable: default");
    }

    #[test]
    fn cold_seed_rides_the_shared_ssh_master_but_reconnect_does_not() {
        // POSH_SSH_SHARE: the foreground cold seed after a `ph host:` choice
        // carries the control path, so its ssh reuses the master the
        // picker's list probe left instead of a second fresh login; every
        // other mux bootstrap property is the daemon's own.
        let control = PathBuf::from("/run/u/posh/ssh/%C");
        let seed = seed_ssh_options(Family::Auto, None, Some(control.clone()));
        assert_eq!(seed.control_path, Some(control));
        assert_eq!(
            crate::remote::sshwrap::ssh_args(&seed),
            vec![
                "-a",
                "-o",
                "ConnectTimeout=60",
                "-o",
                "ControlMaster=auto",
                "-o",
                "ControlPath=/run/u/posh/ssh/%C",
                "-o",
                "ControlPersist=60",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=2",
            ]
        );
        // Sharing off (POSH_SSH_SHARE=0 resolves to no control path): the
        // seed is byte-identical to the daemon's own bootstrap.
        let unshared = seed_ssh_options(Family::Auto, None, None);
        assert_eq!(
            crate::remote::sshwrap::ssh_args(&unshared),
            crate::remote::sshwrap::ssh_args(&mux_ssh_options(Family::Auto, None))
        );
    }

    #[test]
    fn mux_gate_off_keeps_the_bootstrap_byte_identical() {
        // The opt-out contract (POSH_MUX=0, the post-promotion rollback
        // switch): the construction sites see exactly what
        // resolve_agent_source produced, no ensure call, no handle — and the
        // bootstrap wire string is byte-identical to the pre-M1 legacy
        // (`-A` rides when forwarding resolved on).
        let source = PathBuf::from("/run/user/1000/agent.sock");
        let (agent_source, handle) = apply_mux_gate(false, Some(source.clone()), |_| {
            panic!("mux off must never ensure an endpoint")
        });
        assert!(handle.is_none());
        assert_eq!(agent_source, Some(source));
        let cmd =
            crate::remote::sshwrap::remote_command(&opts_with(agent_source), &[], &[]);
        assert_eq!(cmd, "posh-server new -A");
        // And forwarding-off stays byte-identical too.
        let (agent_source, handle) =
            apply_mux_gate(false, None, |_| panic!("mux off must never ensure"));
        assert!(handle.is_none());
        assert_eq!(agent_source, None);
        let cmd =
            crate::remote::sshwrap::remote_command(&opts_with(agent_source), &[], &[]);
        assert_eq!(cmd, "posh-server new");
    }

    #[test]
    fn mux_gate_on_moves_forwarding_ownership_to_the_endpoint() {
        // mux on + forwarding on: the endpoint owns forwarding — the session
        // bootstrap runs with agent_source None (no `-A`, no per-session
        // srv endpoint) and the handle is held for the invocation.
        let source = PathBuf::from("/run/user/1000/agent.sock");
        let seen = std::cell::RefCell::new(None);
        let (agent_source, handle) = apply_mux_gate(true, Some(source.clone()), |s| {
            *seen.borrow_mut() = Some(s.to_path_buf());
            Ok(fake_handle())
        });
        assert_eq!(
            seen.borrow().as_deref(),
            Some(source.as_path()),
            "the endpoint inherits the invocation's resolved agent source"
        );
        assert_eq!(agent_source, None, "session bootstrap forwards nothing");
        assert!(handle.is_some(), "the ref is held for the invocation");
        let cmd =
            crate::remote::sshwrap::remote_command(&opts_with(agent_source), &[], &[]);
        assert_eq!(cmd, "posh-server new", "no -A on the session bootstrap");
    }

    #[test]
    fn mux_gate_with_forwarding_off_skips_the_endpoint_entirely() {
        // mux on but forwarding resolved off: nothing for the endpoint to
        // OWN — no spawn, no handle, bootstrap unchanged.
        //
        // An endpoint CAN now be session-only, so this is no longer "the mux
        // exists to carry agent forwarding". It stays because of WHERE this
        // gate sits: the per-invocation fallback, where the attach makes its
        // own ssh connection and is NOT riding the endpoint. One ensured
        // here would carry no session and have no agent to serve — an ssh
        // bootstrap, a double fork and an idle UDP connection for nothing.
        // A forwarding-off attach gets its session-only endpoint on the M2
        // path instead, which ensures one directly.
        let (agent_source, handle) = apply_mux_gate(true, None, |_| {
            panic!("no forwarding and not riding the endpoint ⇒ no spawn")
        });
        assert_eq!(agent_source, None);
        assert!(handle.is_none());
    }

    #[test]
    fn mux_gate_failure_falls_back_to_per_connection_forwarding() {
        // Failure posture: any ensure_mux failure warns and proceeds with
        // per-connection forwarding exactly as today — never strand the
        // user agentless.
        let source = PathBuf::from("/run/user/1000/agent.sock");
        let (agent_source, handle) = apply_mux_gate(true, Some(source.clone()), |_| {
            Err(util::Error::from("endpoint exploded"))
        });
        assert_eq!(agent_source, Some(source), "fallback keeps the session's -A");
        assert!(handle.is_none());
        let cmd =
            crate::remote::sshwrap::remote_command(&opts_with(agent_source), &[], &[]);
        assert_eq!(cmd, "posh-server new -A");
    }

    #[test]
    fn posh_mux_is_default_on_with_the_shared_off_switch() {
        // Promotion (FDR 0014 stable bar): the gate is DEFAULT ON — unset,
        // empty, and truthy spellings all select the mux; only the explicit
        // off set disables it (no env mutation: the parser is pinned
        // directly). Same off-switch convention as POSH_SESSION_FRAMES.
        assert!(parse_mux_gate(None), "unset must select the mux");
        for v in ["", "1", "true", "TRUE", "on", "On", "yes", "YES"] {
            assert!(parse_mux_gate(Some(v)), "{v:?} must select the mux");
        }
        for v in ["0", "false", "off", "no", "FALSE", " off "] {
            assert!(!parse_mux_gate(Some(v)), "{v:?} must switch the mux off");
        }
        // Convention switch pinned deliberately: pre-promotion these were
        // outside env_value_on's truthy set and therefore OFF; under the
        // default-on off-switch shape, unrecognized values are ON.
        for v in ["2", "enable"] {
            assert!(parse_mux_gate(Some(v)), "{v:?} is not the off switch");
        }
    }

    #[test]
    fn hostname_is_nonempty_and_client_id_shape_is_safe() {
        let h = hostname();
        assert!(!h.is_empty());
        // client_id() is hostname (or override) through sanitize_id; the
        // sanitized form of whatever it returns must be itself.
        let id = client_id();
        assert!(!id.is_empty());
        assert_eq!(sanitize_id(&id), id, "client_id must already be sanitized");
    }

    /// posh#290: two endpoints on one client host give their remote halves
    /// different names; one endpoint always gives the same one.
    #[test]
    fn each_local_endpoint_gives_its_remote_half_its_own_stable_id() {
        let dir_a = Path::new("/run/user/1/posh/mux");
        let dir_b = Path::new("/tmp/posh-1/mux");
        let id = endpoint_client_id("laptop", dir_a, "server.example");
        assert_eq!(id, endpoint_client_id("laptop", dir_a, "server.example"), "stable across reconnects");
        assert!(id.starts_with("laptop."), "{id}");
        assert_eq!(sanitize_id(&id), id, "the id stays in the remote's charset");
        assert_ne!(id, endpoint_client_id("laptop", dir_b, "server.example"), "another POSH_DIR");
        assert_ne!(id, endpoint_client_id("laptop", dir_a, "server.example-4"), "another family");
        assert_ne!(id, endpoint_client_id("laptop", dir_a, "other.example"), "another host");
    }

    // --- The M1 E2E (Task 5, docs/plans/2026-07-28-mux-endpoint-m1-impl.md):
    // the FDR 0014 promotion-criteria run for posh#136. ---
    //
    // The pre-M1 shape this answers (reproduced conceptually, not re-run):
    // each forwarded invocation stood up its own connection with a per-pid
    // `srv-<pid>.sock` endpoint, and the remote `agent/sock` was a symlink
    // ELECTED among them — so a client going idle or dying while its endpoint
    // owned the link forced a handoff, whose unusable window measured 9.9 s
    // before the posh#152 interim and zero-at-the-edge after (see
    // `remote::agent::tests::handoff_repoints_to_the_active_sibling_on_the_inactivity_edge`
    // — still an election among per-connection processes, explicitly not the
    // FDR 0014 bar).
    //
    // Under POSH_MUX (M1) both invocations share ONE mux endpoint whose
    // agent-only connection is the destination's sole agent-capable
    // connection, so from a single client host `agent/sock` has exactly one
    // owner BY CONSTRUCTION: a client departing is a local refcount decrement
    // the remote never even observes. The FDR 0014 bar this proves: with two
    // forwarded invocations SHARING the endpoint — sequential ensure calls,
    // the common shape of a second invocation joining a live endpoint; the
    // cold-start CONCURRENT race is pinned separately by
    // `ensure_mux_conn_concurrent_cold_start_races_to_one_daemon` — a real
    // `ssh-add -l` through the remote `agent/sock` succeeds; after one
    // client is killed, the OTHER's forwarding keeps working with ZERO
    // handoff window — every probe from the instant of departure succeeds
    // (no SSH_AGENT_FAILURE, which would surface as a failed `ssh-add -l`),
    // and the symlink target never changes.
    //
    // Real components, per the suite's layering (server.rs agent E2Es): a
    // real `ssh-agent` holding a real key behind the daemon's proxy; the REAL
    // `posh server agent --client-id ...` BINARY as the remote — spawned over
    // loopback via its own `POSH CONNECT` handshake, the suite's stand-in for
    // the ssh bootstrap (whose command bytes sshwrap's tests pin) — and the
    // REAL `mux_loop` + `ensure_mux_conn` client half as the two invocations
    // (the spawn seam stands in for run_daemon's fork, exactly as the Task 4
    // tests drive it). #[ignore]: needs the posh binary + ssh tooling, absent
    // from the hermetic sandbox; run with `just debug-agent-e2e`.
    #[test]
    #[ignore = "mux M1 E2E; needs the posh binary + ssh tooling; run with --ignored"]
    fn agent_forward_mux_m1_two_sequential_invocations_one_owner_zero_handoff_window() {
        use std::io::BufRead;
        use std::process::{Command, Stdio};

        // The posh binary cargo builds alongside this test.
        let posh_bin = {
            let exe = std::env::current_exe().expect("current_exe");
            exe.parent()
                .and_then(|p| p.parent())
                .expect("target/<profile> dir")
                .join("posh")
        };
        assert!(
            posh_bin.exists(),
            "posh binary not found at {posh_bin:?} (cargo test should have built it)"
        );

        let local_base = temp_base(); // mux socket + the real agent's socket
        let remote_base = temp_base(); // the remote server's POSH_DIR

        // (1) A real ssh-agent holding an ephemeral key; the fingerprint
        // `ssh-add -l` must report through the forwarded path.
        let key_path = local_base.join("id_ed25519");
        assert!(
            Command::new("ssh-keygen")
                .args(["-t", "ed25519", "-N", "", "-C", "posh-mux-m1-e2e", "-q", "-f"])
                .arg(&key_path)
                .status()
                .expect("run ssh-keygen")
                .success(),
            "ssh-keygen failed"
        );
        let fp_out = Command::new("ssh-keygen")
            .arg("-lf")
            .arg(key_path.with_extension("pub"))
            .output()
            .expect("run ssh-keygen -lf");
        let fp_text = String::from_utf8_lossy(&fp_out.stdout);
        let fingerprint = fp_text
            .split_whitespace()
            .find(|t| t.starts_with("SHA256:"))
            .expect("a SHA256 fingerprint")
            .to_string();
        let real_agent_sock = local_base.join("real-agent.sock");
        let mut agent = Command::new("ssh-agent")
            .arg("-D")
            .arg("-a")
            .arg(&real_agent_sock)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn ssh-agent");
        let deadline = now_ms() + 5_000;
        while !real_agent_sock.exists() {
            assert!(now_ms() < deadline, "ssh-agent never bound its socket");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(
            Command::new("ssh-add")
                .arg(&key_path)
                .env("SSH_AUTH_SOCK", &real_agent_sock)
                .status()
                .expect("run ssh-add")
                .success(),
            "ssh-add failed to load the key into the real agent"
        );

        // (2) The REAL agent-only remote: `posh server agent --client-id`
        // (the exact tail run_daemon's ssh bootstrap execs as `posh-server
        // agent ...`), detached via its own POSH CONNECT handshake.
        let mut server = Command::new(&posh_bin)
            .args(["server", "-p", "63500:63549", "agent", "--client-id", "m1e2e"])
            .env("LC_ALL", "C.UTF-8")
            .env("POSH_DIR", &remote_base)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn posh server agent");
        let connect = std::io::BufReader::new(server.stdout.take().expect("server stdout piped"))
            .lines()
            .map_while(|line| line.ok())
            .find(|l| l.starts_with("POSH CONNECT "))
            .expect("posh server agent printed POSH CONNECT");
        let _ = server.wait(); // the parent exits right after the double-fork
        let mut fields = connect
            .strip_prefix("POSH CONNECT ")
            .expect("POSH CONNECT prefix")
            .split_whitespace();
        let port: u16 = fields.next().expect("port").parse().expect("port number");
        let udp_key = crate::remote::crypto::Key::from_base64(fields.next().expect("key"))
            .expect("valid base64 key");

        // (3) The mux endpoint: the REAL mux_loop on a thread (run_daemon's
        // grandchild body; the fork + ssh bootstrap are what (2) stands in
        // for), dialing the real remote over loopback and proxying the real
        // ssh-agent. Short linger so teardown can join the thread.
        let mut daemon = None;
        let mut spawned = 0u32;
        let mut spawn = |k: &str| {
            spawned += 1;
            let listener = UnixListener::bind(mux_socket_path_in(&local_base, k)).unwrap();
            let addr = format!("127.0.0.1:{port}").parse().unwrap();
            let conn = Connection::client(addr, &udp_key).unwrap();
            let agent_sock = real_agent_sock.clone();
            let k = k.to_string();
            daemon = Some(std::thread::spawn(move || {
                mux_loop(
                    listener,
                    conn,
                    Some(&agent_sock),
                    1_000,
                    &k,
                    &mut || panic!("this test never reconnects"),
                    WireLiveness::default(),
                )
            }));
            Ok(MuxSpawn::Spawned)
        };

        // (4) TWO forwarded invocations, ensured sequentially — the second
        // joins the live endpoint (the common shape); two session refs on
        // the one endpoint through the real client half. One spawn only.
        // (The cold-start concurrent race is covered by
        // `ensure_mux_conn_concurrent_cold_start_races_to_one_daemon`.)
        let timeout = std::time::Duration::from_secs(20);
        let invocation1 =
            ensure_mux_conn(&local_base, "m1dest", &mut spawn, timeout)
                .unwrap();
        let invocation2 =
            ensure_mux_conn(&local_base, "m1dest", &mut spawn, timeout)
                .unwrap();
        assert_eq!(spawned, 1, "both invocations share the one endpoint");

        // (5) A real `ssh-add -l` through the remote agent/sock lists the
        // key (retrying through the come-up window: the first heartbeat must
        // reach the remote before it can open channels toward us).
        let forwarded_sock = remote_base.join("agent").join("sock");
        let lists_key = || -> (bool, String) {
            let out = Command::new("timeout")
                .arg("4")
                .arg("ssh-add")
                .arg("-l")
                .env("SSH_AUTH_SOCK", &forwarded_sock)
                .output()
                .expect("run ssh-add -l");
            let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
            (out.status.success() && stdout.contains(&fingerprint), stdout)
        };
        let deadline = now_ms() + 15_000;
        let mut came_up = false;
        let mut last = String::new();
        while now_ms() < deadline {
            let (ok, out) = lists_key();
            last = out;
            if ok {
                came_up = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(150));
        }

        // The structural claim: agent/sock is owned by the single mux
        // endpoint (deterministically named), and no per-connection
        // srv-<pid> endpoint exists to elect among.
        let owner_before = std::fs::read_link(&forwarded_sock).ok();
        let srv_endpoints: Vec<String> = std::fs::read_dir(remote_base.join("agent"))
            .map(|rd| {
                rd.flatten()
                    .filter_map(|e| e.file_name().into_string().ok())
                    .filter(|n| n.starts_with("srv-"))
                    .collect()
            })
            .unwrap_or_default();

        // (6) Kill one client: dropping the handle closes its IPC conn —
        // the invocation dying and the invocation idling are the same event
        // to the endpoint (auto-unref). The remote observes NOTHING.
        drop(invocation1);

        // (7) Zero handoff window: from the instant of departure, EVERY
        // probe through agent/sock must keep succeeding — a single failed
        // `ssh-add -l` here is the posh#136 SSH_AGENT_FAILURE — and the
        // symlink target must never change (no election, no repoint).
        let mut survived = came_up;
        let mut probes = 0u32;
        let mut owner_moved = false;
        let post_kill_deadline = now_ms() + 2_000;
        while now_ms() < post_kill_deadline {
            let (ok, out) = lists_key();
            probes += 1;
            if !ok {
                survived = false;
                last = out;
                break;
            }
            if std::fs::read_link(&forwarded_sock).ok() != owner_before {
                owner_moved = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let owner_after = std::fs::read_link(&forwarded_sock).ok();

        // (8) Teardown before asserting. Dropping the second ref arms the
        // 1 s linger; the daemon thread exits on its expiry. The detached
        // remote is then SIGTERMed via its recorded pid (the mux-<id>.pid
        // liveness file) rather than waiting out its 60 s peer timeout.
        drop(invocation2);
        if let Some(d) = daemon {
            let _ = d.join();
        }
        if let Ok(pid) = std::fs::read_to_string(remote_base.join("agent").join("mux-m1e2e.pid"))
        {
            if let Ok(pid) = pid.trim().parse::<i32>() {
                // SAFETY: plain kill(2) on a recorded pid; no memory involved.
                unsafe { libc::kill(pid, libc::SIGTERM) };
            }
        }
        let _ = agent.kill();
        let _ = agent.wait();
        std::fs::remove_dir_all(&local_base).ok();
        std::fs::remove_dir_all(&remote_base).ok();

        assert!(
            came_up,
            "ssh-add -l via the mux-owned agent/sock never listed the key \
             (fingerprint {fingerprint}); last stdout: {last:?}"
        );
        assert_eq!(
            owner_before.as_deref().and_then(|p| p.to_str()),
            Some("mux-m1e2e.sock"),
            "agent/sock is owned by the single mux endpoint"
        );
        assert!(
            srv_endpoints.is_empty(),
            "no per-connection srv endpoints exist to elect among: {srv_endpoints:?}"
        );
        assert!(
            survived,
            "ssh-add -l failed after the first client departed (probe {probes}) — \
             the posh#136 window reappeared; last stdout: {last:?}"
        );
        assert!(probes > 0, "the post-departure window was actually probed");
        assert!(
            !owner_moved && owner_after == owner_before,
            "agent/sock changed owner across the departure ({owner_before:?} -> \
             {owner_after:?}); ownership must be structural, not elected"
        );
    }
}
