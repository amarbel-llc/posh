//! Thin frame relay (RFC 0008 §3 / FDR 0012 Phase 3): a frame-capable CLIENT of
//! the session daemon's Unix socket that forwards the daemon's `ServerFrame`
//! stream to a remote roaming client over the AEAD-UDP transport, bridging the
//! UDP client's input back to the daemon as `Tag::Input`.
//!
//! # DNR — superseded by M2 (ADR 0007)
//!
//! This path is scheduled for removal: M2 (the mux session channel,
//! `remote::mux`) is the surviving ingress. **No new features here — bug
//! fixes only**; anything new lands on M2, and a feature that cannot be
//! expressed over M2 is a signal to fix M2, not to extend this module. The
//! known gap that motivated the decision: an FDR 0012 re-home performed here
//! is never reported to the roaming client (see the `switch_to` block in
//! `relay_loop`), so viewport-side bookkeeping — the FDR 0016 session stack —
//! cannot work over a relay. M2 reports it (`SESSION_WIRE_SWITCH`). See
//! `docs/decisions/0007-converge-on-m2-retire-relay-and-architecture-a.md`
//! for the removal sequence.
//!
//! # Single-model invariant
//!
//! Unlike the legacy `remote::server` (FDR 0001 Architecture A, which owns a
//! second `posh_term::Terminal` + `FrameProducer` and re-models the inner
//! session), the relay owns NO terminal model. The daemon is the single frame
//! producer; local and remote clients consume the same frames from it. This
//! module's frames path therefore constructs no `posh_term::Terminal`,
//! `FrameProducer`, `Overlay`, `ScreenSwitchFilter`, or wedge-watchdog — that
//! absence IS the single-model assertion. (`posh_term::Terminal` appears only in
//! `#[cfg(test)]`, as the daemon/client MODELS the test drives around the relay.)
//!
//! # Scope — through Task 3.1b (loss / roam / resync recovery)
//!
//! The relay holds a fixed-size O(1) retransmit buffer ([`HeldFrame`]): the
//! latest re-wrapped unacked visible frame plus the latest unacked scrollback
//! frame, and nothing more. Because the daemon runs this client's
//! `FrameProducer` in lossy, ack-gated mode (`CAP_LOSSY`, Task 3.0), every
//! unacked visible frame anchors at the client's last *acked* base, so each new
//! one SUPERSEDES the previous — retransmitting the newest brings the client
//! fully current; a scrollback frame threads off the visible frame it follows
//! (posh#181), so the pair is resent together. The relay therefore never
//! retains more than one of each, even across a roam (the UDP peer silent while
//! the screen keeps changing — each new daemon frame just replaces the held
//! one). It:
//!
//! - retransmits the held frame on the RTO (`conn.rto()`), gated on a reachable
//!   peer, and drops it when the client's cumulative `acked_frame` reaches it;
//! - heartbeats an Empty frame on a static screen (`HEARTBEAT_INTERVAL`) so the
//!   client keeps hearing input acks + peer-liveness when the screen is idle;
//! - forwards a client base-sum divergence (`CLIENT_FLAG_RESYNC`) as a
//!   `Tag::FrameAck` with `FRAME_ACK_RESYNC`, so the daemon drops its base and its
//!   next frame is a recovering `Full`, and discards the diverged held frame.
//!
//! # Agent forwarding (Task 3.2)
//!
//! The relay TERMINATES the transport-scoped agent caps (`CAP_AGENT_FORWARD`/
//! `CAP_AGENT_DATA`/`CAP_AGENT_ACK`, RFC 0008 §4): it owns the remote
//! [`AgentEndpoint`] (the `agent/sock` a session shell dials as its
//! `SSH_AUTH_SOCK`) and proxies agent bytes to the UDP client over the frame
//! stream, lifted verbatim from the legacy `server_loop`. Those caps NEVER reach
//! the daemon — [`content_caps`] forwards only MORPH/SCROLLBACK/BASE_SUM into the
//! daemon Init. Because the DAEMON (not the relay) owns the session shell in this
//! model, the relay seeds `SSH_AUTH_SOCK` into its OWN process env before
//! creating the session ([`run`]); the double-forked daemon inherits that environ
//! at fork, so a session CREATED through a forwarding relay gets the stable
//! `agent/sock`. (An already-running session's shell keeps the `SSH_AUTH_SOCK` it
//! was born with — the #103 limitation, out of scope for FDR 0011.)
//!
//! # Bootstrap + rollback (Task 3.3)
//!
//! [`run`] is reached from `main::cmd_server_relay` (the `posh-server new … relay`
//! verb). Before entering the steady loop it reads the daemon's FIRST content
//! record: a frames-on daemon replies `Tag::Frame` (steady single-model relay); a
//! frames-off / pre-frames daemon replies `Tag::Output`, and the relay tears down
//! its frame path and runs the LEGACY [`crate::remote::server::server_loop`] with
//! an inner `posh attach` PTY ([`fallback_to_server`]), reusing the already-peered
//! `conn`. That fallback is the ONE place the single-model invariant yields (it
//! legitimately constructs the second `posh_term::Terminal`); the happy path stays
//! `Terminal`-free. The client-side `POSH_RELAY=0` lever (in `main`) is the other
//! rollback: it never emits a relay bootstrap at all.
//!
//! Some helpers here are still exercised only from `#[cfg(test)]`, hence the
//! module-level `dead_code` allow.
#![allow(dead_code)]

use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;

use crate::pty;
use crate::remote::agent::AgentEndpoint;
use crate::remote::caps::{self, Cap};
use crate::remote::channel;
use crate::remote::datagram::{Connection, SEND_INTERVAL_MIN};
use crate::remote::introspect;
use crate::remote::server::{send_on_channel, send_payload, server_loop};
use crate::remote::sync::{
    self, AgentStream, ClientMessage, FragmentAssembly, Fragmenter, FrameBody, InputInbox,
    ServerFrame, FLAG_SHUTDOWN,
};
use crate::session::ipc::{self, FrameBuffer, Tag};
use crate::session::{self, Config};
use crate::util::{self, Result};

/// The daemon connection, held as a replaceable FIELD rather than a construction
/// invariant (RFC 0008 §3 / FDR 0012 "retarget-readiness"). A retarget — NOT
/// built in Phase 3 — would drop `link`, `connect_or_create` a new daemon socket,
/// re-Init, and bump `frame_offset` so the new daemon's `frame_num = 1` Full is
/// not rejected as stale by the UDP client (`framereplay.rs`:
/// `if frame.frame_num < applied_num`). `frame_offset` is 0 throughout Phase 3.
/// pub(crate): the M2 mux peer (`server.rs::mux_peer_loop`) holds one of
/// these per session channel — the §3 contract's per-session state must not
/// fork between the single-session relay and the channel table.
pub(crate) struct DaemonLink {
    pub(crate) stream: UnixStream,
    pub(crate) read: FrameBuffer,
    pub(crate) write: Vec<u8>,
    pub(crate) frame_offset: u64,
}

/// ONE daemon connection's bridge state — everything a bridge rebuilds when
/// it (re)links to a session daemon, and NOTHING that belongs to the
/// viewport side. Lifetime is the partition (posh#184/#186 post-mortem):
///
/// - **daemon leg** (this struct): the link, the single held unacked frame,
///   the highest client ack forwarded, the owed-ack flag. A resume-base
///   Link, and an FDR 0012 §3.1 re-home, each REPLACE the whole leg — there
///   is no per-field reset list to get wrong.
/// - **viewport side** (the owner's remaining fields): the reliable input
///   inbox, echo-ack maturity, geometry, the frame ceiling, the sticky
///   frame flags, the negotiated caps. The viewport's outbox and applied
///   frame number keep counting across a switch, so these MUST persist.
///
/// The ONE constructor seeds both offset translations from the same
/// `ceiling`, so an ack for a frame an EARLIER producer numbered can never
/// reach `acked_forwarded - frame_offset` below zero ([`Self::forward_ack`]).
/// Held by the per-invocation relay ([`relay_loop`]) and per channel by the
/// M2 endpoint (`server.rs::SessionBridge`).
pub(crate) struct DaemonLeg {
    pub(crate) link: DaemonLink,
    pub(crate) held: HeldFrame,
    /// Highest client `acked_frame` (CLIENT numbering) already forwarded to
    /// the daemon as a `Tag::FrameAck`. Invariant: `>= link.frame_offset`.
    pub(crate) acked_forwarded: u64,
    /// An input/resync ack is owed and no visible frame has carried it yet.
    pub(crate) ack_due: bool,
}

impl DaemonLeg {
    /// Link a fresh daemon stream ABOVE `ceiling` — the client's frame
    /// ceiling: 0 on a first attach, the resume base on a reconnect
    /// (posh#162), the bridge's `last_frame_num` on a re-home (FDR 0012) —
    /// queueing the §3 lossy `Init` (`content` + size) and the `Resize`.
    /// The stream is made non-blocking here (the loops poll it).
    pub(crate) fn link(
        stream: UnixStream,
        ceiling: u64,
        (rows, cols): (u16, u16),
        content: &[Cap],
    ) -> Result<DaemonLeg> {
        stream.set_nonblocking(true)?;
        let mut link = DaemonLink {
            stream,
            read: FrameBuffer::new(),
            write: Vec::new(),
            frame_offset: ceiling,
        };
        ipc::append_frame(&mut link.write, Tag::Init, &init_payload(rows, cols, content));
        ipc::append_frame(&mut link.write, Tag::Resize, &ipc::encode_resize(rows, cols));
        Ok(DaemonLeg::adopt(link))
    }

    /// Adopt a link whose `Init` the caller already queued or sent (the
    /// relay's path-selection read consumes the daemon's first record before
    /// the loop starts). Seeds from the link's own `frame_offset`.
    pub(crate) fn adopt(link: DaemonLink) -> DaemonLeg {
        DaemonLeg {
            acked_forwarded: link.frame_offset,
            link,
            held: HeldFrame::default(),
            ack_due: false,
        }
    }

    /// The daemon socket's fd, read LIVE — never capture it across a sweep
    /// that may re-home the leg (posh#184: the captured fd of the replaced
    /// link was closed, and draining through it closed the channel).
    pub(crate) fn fd(&self) -> std::os::fd::RawFd {
        self.link.stream.as_raw_fd()
    }

    /// Apply the client's cumulative `acked_frame`: release the held frame it
    /// confirms, and forward a `Tag::FrameAck` (in the DAEMON's numbering) so
    /// the daemon advances its diff base — `resync` additionally sets
    /// `FRAME_ACK_RESYNC` (the daemon drops its base; the diverged held frame
    /// is discarded). An ack at/below the seed is for a frame an earlier
    /// producer numbered and is NOT forwarded. Returns whether an ack was
    /// queued.
    pub(crate) fn forward_ack(&mut self, acked_frame: u64, resync: bool) -> bool {
        self.held.drop_if_acked(acked_frame);
        if acked_frame <= self.acked_forwarded && !resync {
            return false;
        }
        self.acked_forwarded = self.acked_forwarded.max(acked_frame);
        let Some(daemon_num) = self.acked_forwarded.checked_sub(self.link.frame_offset) else {
            debug_assert!(false, "acked_forwarded below frame_offset: leg seeded wrong");
            return false;
        };
        let ack_flags = if resync { ipc::FRAME_ACK_RESYNC } else { 0 };
        ipc::append_frame(
            &mut self.link.write,
            Tag::FrameAck,
            &ipc::encode_frame_ack(daemon_num, ack_flags),
        );
        if resync {
            self.held.clear();
        }
        true
    }
}

/// The client's CONTENT caps to forward into the daemon Init: MORPH / SCROLLBACK
/// / BASE_SUM (RFC 0008 §4). The agent caps (6/7/8) are relay-TERMINATED (Task
/// 3.2) and MUST NOT reach the daemon; CAP_DIAG/CAP_METRICS are answered by the
/// relay from its own transport state — so neither category is forwarded here.
/// The RFC 0014 client-introspection entries in a client message, to be
/// forwarded to the daemon verbatim (§3): identity, state, upstream — plus
/// the RFC 0013 §5.2 activity-label request (id 15), which only the daemon
/// can answer (it owns the PTY and the title). Nothing else is forwarded
/// here — every other client cap is relay-terminated or negotiated on Init
/// (`content_caps`).
pub(crate) fn forwarded_client_caps(client_caps: &[Cap]) -> Vec<Cap> {
    client_caps
        .iter()
        .filter(|c| {
            matches!(
                c.id,
                caps::CAP_CLIENT_IDENT
                    | caps::CAP_CLIENT_STATE
                    | caps::CAP_CLIENT_UPSTREAM
                    | caps::CAP_SESSION_ACTIVITY
            )
        })
        .cloned()
        .collect()
}

pub(crate) fn content_caps(client_caps: &[Cap]) -> Vec<Cap> {
    [caps::CAP_MORPH, caps::CAP_SCROLLBACK, caps::CAP_BASE_SUM]
        .iter()
        .filter_map(|&id| caps::find(client_caps, id).cloned())
        .collect()
}

/// The relay-TERMINATED agent caps to stamp onto an OUTGOING frame toward the
/// UDP client (RFC 0008 §4, lifted from `server.rs:998-1014`). `CAP_AGENT_FORWARD`
/// advertises the endpoint so the client may begin; the `CAP_AGENT_DATA` chunks +
/// `CAP_AGENT_ACK` are emitted only once the client has advertised back
/// (`agent_seen`), never before (RFC 0001). Empty when forwarding is inactive.
/// Takes `&mut` solely to record what it emitted into the stream's posh#142
/// counters — the relay is a third encode site beside `server.rs` and
/// `client.rs`, and an uninstrumented one would report `sent=0` while `queued`
/// grew, i.e. "nothing on the wire" for a connection actively carrying agent
/// traffic. Wrong in the safe direction, but still wrong.
/// BASELINE ONLY: on enveloped connections ids 6/7/8 are retired (RFC 0011
/// §7) — agent traffic rides its own `agent`-kind channels — so `enveloped`
/// empties this unconditionally.
fn agent_caps(
    stream: &mut AgentStream,
    agent_seen: bool,
    has_endpoint: bool,
    enveloped: bool,
) -> Vec<Cap> {
    let mut extras = Vec::new();
    if has_endpoint && !enveloped {
        extras.push(Cap {
            id: caps::CAP_AGENT_FORWARD,
            payload: vec![],
        });
        if agent_seen {
            let data = caps::encode_agent_data(stream.send_base(), stream.pending());
            stream.mark_sent(
                data.iter()
                    .map(|c| c.payload.len() - caps::AGENT_DATA_OFFSET_LEN)
                    .sum::<usize>(),
            );
            extras.extend(data);
            extras.push(caps::encode_agent_ack(stream.recv_ack()));
        }
    }
    extras
}

/// The daemon `Tag::Init` payload: the 4-byte resize prefix then the RFC 0001
/// table `own_table(content_caps ++ CAP_LOSSY)`. `CAP_LOSSY` opts the daemon's
/// per-client `FrameProducer` into ack-gated, base-anchored mode (no self-ack;
/// RFC 0008 §3), so the base advances only on a forwarded `Tag::FrameAck`.
pub(crate) fn init_payload(rows: u16, cols: u16, content: &[Cap]) -> Vec<u8> {
    let mut table = content.to_vec();
    table.push(Cap {
        id: caps::CAP_LOSSY,
        payload: vec![],
    });
    let mut payload = ipc::encode_resize(rows, cols).to_vec();
    payload.extend_from_slice(&caps::encode_table(&caps::own_table(&table)));
    payload
}

/// Re-wrap a daemon frame's transport header for the UDP client: the daemon's
/// body, flags, and content caps are forwarded verbatim (the daemon is the frame
/// producer), but the frame number carries the retarget `frame_offset` seam and
/// the input/echo acks are the relay's own (the daemon sends 0). RFC 0008 §3.
pub(crate) fn rewrap(
    daemon: ServerFrame,
    frame_offset: u64,
    input_ack: u64,
    echo_ack: u64,
) -> ServerFrame {
    ServerFrame {
        flags: daemon.flags,
        caps: daemon.caps,
        frame_num: daemon.frame_num + frame_offset,
        input_ack,
        echo_ack,
        body: daemon.body,
    }
}

/// The relay's O(1) retransmit buffer (RFC 0008 §3): at most ONE unacked
/// visible frame — the latest re-wrapped `ServerFrame` — plus at most one
/// unacked scrollback frame. The daemon anchors every unacked visible frame
/// at the client's last *acked* base (lossy mode, Task 3.0), so a new visible
/// frame SUPERSEDES the previous one — retransmitting the newest is enough to
/// bring the client fully current. A scrollback frame is the one exception
/// (posh#181): it threads off the visible frame it follows, so the pair must
/// be retransmitted together — a lost visible frame with only its scrollback
/// frame held would leave the client unable to apply either until the next
/// output. Two slots, never a chain: [`hold`](HeldFrame::hold) replaces
/// within its slot, [`drop_if_acked`](HeldFrame::drop_if_acked) releases each
/// on the client's cumulative ack, and [`clear`](HeldFrame::clear) discards
/// both on RESYNC. This fixed bound is the whole point of Model 2 — the
/// alternative (relay-owned reliability) must buffer and retransmit the
/// entire unacked chain, which grows unboundedly on roam.
#[derive(Default)]
pub(crate) struct HeldFrame {
    /// The one unacked visible frame: (re-wrapped `frame_num`, encoded
    /// `ServerFrame` bytes ready to (re)send). `None` when nothing is outstanding.
    visible: Option<(u64, Vec<u8>)>,
    /// The one unacked scrollback frame, same shape. Threads off `visible` (or
    /// an already-acked visible frame), so it is resent right after it.
    scrollback: Option<(u64, Vec<u8>)>,
}

impl HeldFrame {
    /// Supersede the previously-held frame of the same kind with the newest
    /// one. O(1): this replaces within its slot, it never appends — the
    /// supersession invariant makes one of each enough.
    pub(crate) fn hold(&mut self, frame_num: u64, encoded: Vec<u8>, scrollback: bool) {
        let slot = if scrollback { &mut self.scrollback } else { &mut self.visible };
        *slot = Some((frame_num, encoded));
    }

    /// Release each held frame once the client's cumulative `acked_frame`
    /// reaches it: the client has it, so there is nothing left to retransmit.
    /// Idempotent (a no-op when nothing is held or the ack is still behind).
    pub(crate) fn drop_if_acked(&mut self, acked_frame: u64) {
        for slot in [&mut self.visible, &mut self.scrollback] {
            if slot.as_ref().is_some_and(|(num, _)| acked_frame >= *num) {
                *slot = None;
            }
        }
    }

    /// Discard the held frames unconditionally: on a base-sum divergence
    /// (`CLIENT_FLAG_RESYNC`) they diff against a base the client rejected, so
    /// the daemon's forced `Full` — not these frames — re-establishes the client.
    pub(crate) fn clear(&mut self) {
        self.visible = None;
        self.scrollback = None;
    }

    pub(crate) fn is_held(&self) -> bool {
        self.visible.is_some() || self.scrollback.is_some()
    }

    /// The encoded bytes of the held frames for a resend, visible first (the
    /// scrollback frame threads off it, so the client needs it first).
    pub(crate) fn frames(&self) -> impl Iterator<Item = &[u8]> {
        self.visible
            .iter()
            .chain(self.scrollback.iter())
            .map(|(_, bytes)| bytes.as_slice())
    }

    /// The newest held frame's re-wrapped number (test/observability).
    fn frame_num(&self) -> Option<u64> {
        self.visible
            .iter()
            .chain(self.scrollback.iter())
            .map(|(num, _)| *num)
            .max()
    }
}

/// Whether a frame is a scrollback body — the [`HeldFrame`] slot it occupies.
pub(crate) fn is_scrollback_frame(frame: &ServerFrame) -> bool {
    matches!(
        frame.body,
        FrameBody::Scrollback { .. } | FrameBody::Scrollback2 { .. }
    )
}

/// Run the frame relay: handshake with the UDP client, connect to (or create)
/// the session daemon as a lossy frame client, then forward frames until the
/// daemon exits or the client quits. The `Connection` is a bound server socket
/// with no peer yet; the handshake learns it. `command` seeds a freshly created
/// session's shell.
pub(crate) fn run(
    mut conn: Connection,
    cfg: &Config,
    name: &str,
    command: Option<Vec<String>>,
    agent_forward: bool,
    channels: bool,
    agent_export: bool,
) -> Result<()> {
    // 1. Handshake: learn the UDP client's terminal size + advertised caps from
    //    its first datagram BEFORE connecting to the daemon, so the daemon Init
    //    carries the right size and forwarded content caps (RFC 0008 §3). The
    //    datagram also teaches `conn` its peer address, so later sends land.
    let (rows, cols, client_caps) = wait_for_handshake(&mut conn, channels)?;

    // Agent forwarding (FDR 0004, Task 3.2): stand up the remote endpoint BEFORE
    // creating the session, and seed SSH_AUTH_SOCK into THIS process's env. In
    // the relay model the DAEMON owns the session shell, so — unlike server::run,
    // which sets SSH_AUTH_SOCK directly in the PTY's shell_env — the relay relies
    // on env inheritance: `ensure_session` double-forks the daemon from this
    // process, so a session CREATED here inherits our environ (incl.
    // SSH_AUTH_SOCK) at fork, and the daemon's `spawn_shell` `putenv`s it into the
    // shell (C5). An already-running session's shell keeps its birth SSH_AUTH_SOCK
    // (the #103 limitation, out of scope for FDR 0011). The agent caps are
    // relay-TERMINATED and never forwarded to the daemon; a best-effort endpoint
    // failure just leaves the session without forwarding rather than refusing it.
    let agent = if agent_forward {
        match AgentEndpoint::from_env() {
            Ok(ep) => Some(ep),
            Err(e) => {
                util::log_write("warn", &format!("agent forwarding disabled: {e}"));
                None
            }
        }
    } else {
        None
    };
    // Seed the session's SSH_AUTH_SOCK into THIS process's env (inherited by
    // the daemon at fork, see above): our own endpoint's path, or the
    // client's export request when the mux endpoint owns forwarding
    // (posh#161; see `SshOptions::agent_export`). Resolved once; the legacy
    // fallback below mirrors the same entry into its shell env.
    let auth_env = crate::remote::agent::session_auth_env(agent.as_ref(), agent_export);
    if let Some((name, value)) = &auth_env {
        std::env::set_var(name, value);
    }

    // 2. Connect to / create the session and Init as a LOSSY, frame-capable
    //    client (mirror session/client.rs: cap-extended Init + a Tag::Resize
    //    re-assert, since a strict daemon drops a non-4-byte Init's size).
    //    `command` is cloned in so a legacy fallback (below) can rebuild the
    //    inner `posh attach` argv.
    let stream = session::connect_or_create(cfg, name, command.clone(), caps::SessionKind::Named)?;
    stream.set_nonblocking(true)?;
    let mut link = DaemonLink {
        stream,
        read: FrameBuffer::new(),
        write: Vec::new(),
        frame_offset: 0,
    };
    let mut content = content_caps(&client_caps);
    // RFC 0014 §3: the relay is itself a daemon client, so its Init carries
    // its OWN identity; the roaming client's entries follow as
    // `Tag::ClientCaps` and the daemon presents this pid as `via=relay`.
    content.push(introspect::encode_client_ident(&introspect::Ident {
        version: env!("POSH_VERSION").into(),
        git_sha: env!("POSH_GIT_SHA").into(),
        pid: std::process::id(),
        start_unix_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0),
    }));
    ipc::append_frame(
        &mut link.write,
        Tag::Init,
        &init_payload(rows, cols, &content),
    );
    ipc::append_frame(
        &mut link.write,
        Tag::Resize,
        &ipc::encode_resize(rows, cols),
    );

    // 3. Path selection (RFC 0008 §3 rollback): the daemon's FIRST content record
    //    decides. `Tag::Frame` ⇒ a frames-on daemon; stay in the single-model
    //    relay (forward that frame, then loop). `Tag::Output` ⇒ a frames-off /
    //    pre-frames daemon; the frame path can't apply, so DROP this daemon link
    //    (the daemon sheds the dead frame-client) and run the legacy inner-PTY
    //    server against a FRESH `posh attach` client of the same daemon, reusing
    //    the already-peered `conn`. No flag day — either daemon works.
    match first_daemon_record(&mut link, &mut conn, channels)? {
        FirstRecord::Frame(frame) => relay_loop_timed(
            conn,
            link,
            (rows, cols),
            agent,
            Some(frame),
            channels,
            content,
            &mut switch_connector,
            crate::remote::server::timeout_env("POSH_SERVER_NETWORK_TMOUT") * 1000,
        ),
        FirstRecord::Output => {
            drop(link); // shed the dead frame-client before the fresh attach
            fallback_to_server(conn, cfg, name, command, agent, auth_env, rows, cols, channels)
        }
        FirstRecord::Closed => Ok(()), // daemon vanished before any content
    }
}

/// The daemon's first content record, which selects the relay's path (RFC 0008
/// §3): a frames-on daemon replies [`FirstRecord::Frame`]; a frames-off /
/// pre-frames daemon replies [`FirstRecord::Output`] (the legacy-fallback
/// trigger); a daemon that closes first is [`FirstRecord::Closed`].
enum FirstRecord {
    Frame(ServerFrame),
    Output,
    Closed,
}

/// Flush the queued Init+Resize to the daemon, then block (polling) until its
/// first content record arrives and classify it (RFC 0008 §3), all while keeping
/// the UDP client alive with heartbeats. `Tag::Frame` ⇒ steady relay; `Tag::Output`
/// ⇒ legacy fallback; `Tag::Exit` or a closed socket ⇒ `Closed`. Non-content
/// records (none expected before the first frame/output) are skipped.
///
/// The daemon greets a new frame-capable client with an attach replay only when
/// the session has produced output (`daemon.rs`: `needs_replay = has_pty_output
/// || overlay.is_some()`), and nothing reaches a connection before its Init is
/// applied (posh#239), so that replay is the first record; on a frames-off daemon that replay is a `Tag::Output`, and every later PTY
/// chunk broadcasts as `Tag::Output` too — so a real interactive session (which
/// prompts at once) classifies immediately. But a session whose create-command
/// prints NOTHING yet (`sleep 30`, a headless worker that computes before
/// printing, a slow rc chain) yields no daemon record for a while, so this can
/// block for seconds.
///
/// During that wait the UDP client must keep HEARING the server, or its 15 s
/// `POSH_CONNECT_TMOUT` (`remote/client.rs`) fires and it ABORTS a perfectly good
/// connection to a quiet session. So this drives the same client servicing the
/// steady `relay_loop` does: an Empty heartbeat (frame_num 0) paced at
/// `HEARTBEAT_INTERVAL`, plus a recv-drain of the client's datagrams so the socket
/// buffer can't overflow on a long wait and `conn` learns a roamed peer address
/// (the payloads are discarded: no input is forwarded pre-session, and the client
/// retransmits its cumulative outbox once `relay_loop` runs).
///
/// The Empty heartbeat flips the client's `heard`/`last_heard` WITHOUT advancing
/// its `applied_num` (`FrameBody::Empty` never applies), so the first real frame
/// still applies over it — a `FrameProducer` numbers its first visible frame one,
/// above the client's initial zero — and a fallback's `server_loop`, which
/// likewise starts numbering at one, is unaffected. The heartbeats ride a throwaway
/// `Fragmenter` whose ids restart from `relay_loop`'s fresh one, which is harmless:
/// `FragmentAssembly` switches to any incoming id (no back-rejection, no
/// completed-id dedup) and single-fragment Empty frames leave no partial state.
fn first_daemon_record(
    link: &mut DaemonLink,
    conn: &mut Connection,
    enveloped: bool,
) -> Result<FirstRecord> {
    // The daemon will not send anything until it has our Init+Resize. This must
    // go out whole — a partial write would hand the daemon a corrupt frame — so
    // a short write (budget spent) is an error, not silent loss.
    if !link.write.is_empty() {
        let written = util::write_all_retry(link.stream.as_raw_fd(), &link.write, 5000)?;
        if written < link.write.len() {
            return Err(util::Error::Io(std::io::ErrorKind::TimedOut.into()));
        }
        link.write.clear();
    }
    // Heartbeat machinery for the wait (a throwaway fragmenter/inbox: no client
    // input is accepted here, so the ack offset stays 0). `last_hb = None` fires the
    // first heartbeat on the first iteration, before any poll, so the client hears
    // the server within milliseconds of connect. (A `0` sentinel would NOT work:
    // `now_ms()` is monotonic from a recent base, not epoch ms, so early in the
    // process `now - 0` is a small number below HEARTBEAT_INTERVAL — the first
    // heartbeat would then wait until the clock crossed 3 s.)
    let mut hb_fragmenter = Fragmenter::new();
    let idle_inbox = InputInbox::new();
    let mut last_hb: Option<u64> = None;
    loop {
        // Drain any records already buffered from a prior read.
        loop {
            match link.read.next() {
                Ok(Some(frame)) => match frame.tag {
                    Tag::Frame => {
                        return Ok(FirstRecord::Frame(ServerFrame::decode(&frame.payload)?));
                    }
                    Tag::Output => return Ok(FirstRecord::Output),
                    Tag::Exit => return Ok(FirstRecord::Closed),
                    _ => {} // skip Ack/Info/etc.; keep waiting for content
                },
                Ok(None) => break,
                Err(e) => return Err(e),
            }
        }
        // Keep the client hearing from us (RFC 0008 §3): an Empty heartbeat paced at
        // HEARTBEAT_INTERVAL, so a slow/quiet session doesn't trip the client's 15 s
        // connect timeout. Gated on a reachable peer (pinned in `wait_for_handshake`).
        let now = util::now_ms();
        let due = last_hb.is_none_or(|t| now.saturating_sub(t) >= sync::HEARTBEAT_INTERVAL);
        if conn.has_remote() && due {
            send_empty(conn, &mut hb_fragmenter, &idle_inbox, 0, 0, 0, &[], enveloped);
            last_hb = Some(now);
        }
        // Wake in time for the next heartbeat even with no fd activity.
        let since_hb = last_hb.map_or(0, |t| now.saturating_sub(t));
        let hb_wait = sync::HEARTBEAT_INTERVAL.saturating_sub(since_hb);
        let mut fds = [
            util::pollfd(link.stream.as_raw_fd(), libc::POLLIN),
            util::pollfd(conn.raw_fd(), libc::POLLIN),
        ];
        match util::poll(&mut fds, hb_wait.min(1000) as i32) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
        // Drain client datagrams: `conn.recv()` authenticates each and updates the
        // peer address (roam); the payloads are discarded (see the doc comment).
        if fds[1].revents & libc::POLLIN != 0 {
            while let Ok(Some(_)) = conn.recv() {}
        }
        match link.read.read_from(link.stream.as_raw_fd()) {
            Ok(0) => return Ok(FirstRecord::Closed), // daemon closed the socket
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e)
                if e.kind() == std::io::ErrorKind::ConnectionReset
                    || e.kind() == std::io::ErrorKind::BrokenPipe =>
            {
                return Ok(FirstRecord::Closed);
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// Legacy fallback (RFC 0008 §3 rollback): the daemon streamed `Tag::Output` (a
/// frames-off or pre-frames daemon), so the single-model frame path cannot apply.
/// Run the LEGACY inner-PTY server ([`server_loop`]) with a FRESH
/// `posh [-g GROUP] attach SESSION [command...]` client of the SAME daemon,
/// reusing the already-peered UDP `conn`. This is the one place that legitimately
/// constructs the second `posh_term::Terminal` the relay's happy path forbids —
/// the single-model invariant yields here so frames-on and frames-off daemons both
/// work with no flag day. The bytes read off the relay's own (now-dropped) daemon
/// link are discarded: the inner `posh attach` is an independent client and
/// re-establishes from its own replay.
#[allow(clippy::too_many_arguments)]
fn fallback_to_server(
    conn: Connection,
    cfg: &Config,
    name: &str,
    command: Option<Vec<String>>,
    agent: Option<AgentEndpoint>,
    auth_env: Option<(String, String)>,
    rows: u16,
    cols: u16,
    channels: bool,
) -> Result<()> {
    // Inner client argv: attach to the session (already created by
    // connect_or_create). `-g` is omitted for the default group, matching
    // main::effective_remote_group / remote_session_argv.
    let mut inner: Vec<String> = vec!["posh".into()];
    if cfg.group != "default" {
        inner.push("-g".into());
        inner.push(cfg.group.clone());
    }
    inner.push("attach".into());
    inner.push(name.to_string());
    if let Some(cmd) = &command {
        inner.extend(cmd.iter().cloned());
    }

    // Mirror server::run: a resolved TERM/COLORTERM for the shell, plus the
    // SSH_AUTH_SOCK entry `run` resolved (own endpoint or the posh#161 export).
    // (`run` also seeded it into this process's env before connect_or_create,
    // so a session created here already inherited it; server_loop owns the
    // endpoint and bridges its bytes to the UDP client exactly as the legacy
    // path does.)
    let mut shell_env = crate::terminfo::session_env();
    shell_env.extend(auth_env);
    let child = pty::spawn_shell(Some(&inner), rows, cols, &shell_env, None)?;
    util::set_nonblocking(child.master)?;
    server_loop(conn, child, rows, cols, agent, channels);
    Ok(())
}

/// Block (polling) on the UDP socket until the first authentic, sized
/// `ClientMessage` arrives; return its size + advertised caps. The datagram also
/// pins the server `Connection`'s peer address as a side effect of `recv`.
fn wait_for_handshake(conn: &mut Connection, enveloped: bool) -> Result<(u16, u16, Vec<Cap>)> {
    let mut assembly = FragmentAssembly::new();
    loop {
        let mut fds = [util::pollfd(conn.raw_fd(), libc::POLLIN)];
        match util::poll(&mut fds, 1000) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
        loop {
            match conn.recv() {
                Ok(Some(payload)) => {
                    let Ok(frag) = sync::Fragment::from_bytes(&payload) else {
                        continue;
                    };
                    let Some(assembled) = assembly.add(frag) else {
                        continue;
                    };
                    // RFC 0011 §2/§3.2 (enveloped mode only): a malformed
                    // envelope or a foreign channel discards the instruction,
                    // never the connection. The first ClientMessage is the
                    // session channel's OPEN-bearing instruction (§3.3).
                    let Some(message) = channel::open_instruction(enveloped, &assembled) else {
                        util::log_write(
                            "warn",
                            "discarded instruction: bad envelope or foreign channel",
                        );
                        continue;
                    };
                    let Ok(msg) = ClientMessage::decode(message) else {
                        continue;
                    };
                    if msg.rows > 0 && msg.cols > 0 {
                        return Ok((msg.rows, msg.cols, msg.caps));
                    }
                }
                Ok(None) => continue,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e.into()),
            }
        }
    }
}

/// The production FDR 0012 §3.1 switch connector for [`relay_loop`]:
/// connect-or-create the `[group/]session` daemon (creation runs the default
/// `$SHELL`, as the endpoint's `connect_named_daemon` does).
fn switch_connector(group: &str, session: &str) -> Result<UnixStream> {
    let cfg = Config::new(group)?;
    session::connect_or_create(&cfg, session, None, caps::SessionKind::Named)
}

/// [`relay_loop_timed`] with the network timeout off, for the drives that
/// do not test it.
#[cfg(test)]
#[allow(clippy::too_many_arguments)] // mirrors relay_loop_timed minus the timeout
fn relay_loop(
    conn: Connection,
    link: DaemonLink,
    client_size: (u16, u16),
    agent: Option<AgentEndpoint>,
    first_frame: Option<ServerFrame>,
    enveloped: bool,
    content: Vec<Cap>,
    connect_switch: &mut dyn FnMut(&str, &str) -> Result<UnixStream>,
) -> Result<()> {
    relay_loop_timed(
        conn, link, client_size, agent, first_frame, enveloped, content, connect_switch, 0,
    )
}

/// The relay poll loop (a substituted `server_loop`: the daemon socket fd
/// replaces the PTY fd, and there is no `Terminal`/`FrameProducer`/`Overlay`).
/// Forwards the daemon `ServerFrame` stream out to the UDP client and the client's
/// input/resize/frame-acks back to the daemon.
///
/// `network_tmout_ms` is POSH_SERVER_NETWORK_TMOUT in ms (0 = never, the
/// default): the relay ends after that long without an authentic client
/// datagram, as `server_loop` does (posh#295). Ending drops the daemon link,
/// which the daemon reads as a detach — the session goes on and can be
/// attached again.
#[allow(clippy::too_many_arguments)] // the connector seam tipped it to 8; same precedent as forward_daemon_frame
fn relay_loop_timed(
    mut conn: Connection,
    link: DaemonLink,
    mut client_size: (u16, u16),
    mut agent: Option<AgentEndpoint>,
    first_frame: Option<ServerFrame>,
    enveloped: bool,
    // The negotiated daemon Init caps (client content caps + the relay's own
    // RFC 0014 ident), retained for the FDR 0012 §3.1 in-session switch: on a
    // Tag::Switch the relay re-homes its DaemonLink to the new session and
    // re-Inits with these, so the client's caps are not downgraded. Empty
    // when a caller never switches (the tests).
    content: Vec<Cap>,
    // The FDR 0012 §3.1 switch connector: `(group, session)` → the target
    // session daemon's stream (production: `connect_or_create`). A seam so
    // the in-process drive can hand the relay a socketpair for the target.
    connect_switch: &mut dyn FnMut(&str, &str) -> Result<UnixStream>,
    network_tmout_ms: u64,
) -> Result<()> {
    let mut fragmenter = Fragmenter::new();
    let mut assembly = FragmentAssembly::new();
    // The viewport-side reliable input stream: persists across a re-home
    // (posh#186) — it is NOT part of the daemon leg.
    let mut inbox = InputInbox::new();
    // The daemon leg: link + held frame + forwarded ack + owed ack. A
    // re-home replaces it wholesale (see `DaemonLeg`).
    let mut leg = DaemonLeg::adopt(link);
    // Echo-ack maturity (mosh ECHO_TIMEOUT, as `server_loop` keeps it): input
    // forwarded to the daemon counts as echoed into the screen only after the
    // grace period, so the client validates/retires predictions against a
    // frame that actually carries the echo. See `forward_daemon_frame`.
    let mut echo = sync::EchoAck::new();
    // The last daemon frame's sticky client-side flags — FLAG_ECHO (FDR 0006,
    // the optimistic-echo gate) and FLAG_OVERLAY (FDR 0008 / posh#178, the
    // shell-overlay indicator) — re-stamped onto the relay's own Empties so a
    // heartbeat between visible frames never flips either off client-side.
    const CARRIED_FLAGS: u8 = sync::FLAG_ECHO | sync::FLAG_OVERLAY;
    let mut frame_flags: u8 = first_frame.as_ref().map_or(0, |f| f.flags & CARRIED_FLAGS);
    // Agent forwarding (FDR 0004, Task 3.2): the bidirectional agent byte stream
    // the relay TERMINATES, and the peer's per-message AGENT_FORWARD latch.
    // `agent_seen` gates our own AGENT_DATA/ACK emission (RFC 0001: never before
    // seeing the peer's AGENT_FORWARD). Both inert unless `agent` is Some.
    let mut agent_stream = AgentStream::new();
    let mut agent_seen = false;
    // RFC 0011 §5: on ENVELOPED connections the relay terminates agent
    // traffic on per-channel `agent`-kind instructions instead of the
    // retired CAP_AGENT_* entries (§7); baseline keeps the capability path
    // bit-for-bit. Mirrors `server_loop`'s wiring.
    let mut agent_mux = (enveloped && agent.is_some())
        .then(crate::remote::agent::AgentChannelMux::new_server);
    // Last authentic client datagram (ms), for the agent endpoint's stricter
    // peer-liveness gate (AGENT_PEER_ACTIVE) — a roamed-away peer fast-fails a
    // blocked `git push` rather than hanging it.
    let mut last_heard = util::now_ms();
    // The last frame number forwarded to the UDP client, reused as the number of
    // the final `FLAG_SHUTDOWN` frame and the heartbeat Empty frame (an Empty body
    // advances no apply state). Viewport-side: the ceiling a re-home resumes above.
    let mut last_frame_num = 0u64;
    // posh#194: the daemon's `Tag::ExitCause`, held for the shutdown frame.
    let mut exit_cause: Option<caps::SessionEnd> = None;
    // The ms clock of the held frame's last (re)send — also the heartbeat's
    // last-send clock, exactly as `server.rs` shares one `last_send` for
    // retransmit + heartbeat. (The held frame itself lives on `leg`.)
    let mut last_send = 0u64;
    // RFC 0013 introspection: parsed per-message like the other caps. The
    // relay answers from its OWN transport state — content_caps never
    // forwards these requests to the daemon.
    let mut peer_wants_ident = false;
    let mut peer_wants_diag = false; // legacy 224 (debug posture)
    let mut peer_wants_state = false; // released 14
    let ident_cap = crate::remote::server::server_ident_cap();
    // The agent-output empty carrier runs on its OWN clock, NOT `last_send`, so it
    // can never starve the held-frame RTO retransmit: `SEND_INTERVAL_MIN` (20ms) <
    // `MIN_RTO` (50ms), so a shared clock would let a continuously-pending agent
    // stream reset `last_send` every 20ms and keep `since_send >= rto` from ever
    // tripping — a lost visible frame would never retransmit while agent bytes
    // flow (code-review fix). server.rs avoids this differently: its force-ack is
    // gated behind "no outstanding frame" and its retransmit re-encodes fresh
    // caps, so it needs no separate carrier; the relay's pre-encoded held bytes
    // can't carry fresh caps, so it needs the carrier — on an independent clock.
    let mut last_agent_send = 0u64;
    let err_events = libc::POLLHUP | libc::POLLERR | libc::POLLNVAL;

    // The path-selection read in `run` consumed the daemon's first `Tag::Frame`
    // off `link`; replay it here exactly as the in-loop Tag::Frame arm would, with
    // the loop's still-initial state (empty inbox/agent stream, nothing held), so
    // it holds + sends before the steady loop. `None` on the test-driven path.
    if let Some(frame) = first_frame {
        forward_daemon_frame(
            frame,
            &mut conn,
            &mut fragmenter,
            leg.link.frame_offset,
            &inbox,
            echo.ack(),
            &mut agent_stream,
            agent_seen,
            agent.is_some(),
            // Pre-loop: no client message parsed yet, so no requests.
            &[],
            &mut leg.held,
            &mut last_frame_num,
            &mut last_send,
            &mut last_agent_send,
            util::now_ms(),
            enveloped,
        );
    }

    loop {
        // Wake in time to retransmit the held frame (on the RTO) or heartbeat (on
        // HEARTBEAT_INTERVAL) even with no fd activity — mirrors `server.rs`'s
        // select deadline. This `now` only sizes the timeout; the send decisions
        // below re-read the clock post-poll.
        let now = util::now_ms();

        // Agent-forwarding maintenance (FDR 0004): symlink takeover, dead-sock GC,
        // and the stricter AGENT_PEER_ACTIVE (15 s) liveness gate that fast-fails a
        // blocked `git push` when the peer has roamed. Channels the tick closes are
        // framed back onto the outbound agent stream. Lifted from `server.rs`.
        if let Some(ep) = agent.as_mut() {
            let agent_peer_active = conn.has_remote()
                && now.saturating_sub(last_heard) < crate::remote::agent::AGENT_PEER_ACTIVE;
            let recs = ep.tick(agent_peer_active, now);
            match agent_mux.as_mut() {
                // Enveloped: the tick's Close records become terminal
                // instructions on their own channels (RFC 0011 §5).
                Some(mux) => mux.queue_records(&recs),
                None => {
                    for rec in recs {
                        agent_stream.send(&rec);
                    }
                }
            }
        }
        // Pending outbound agent bytes must be ferried promptly (like `server.rs`'s
        // `force_ack`): they ride an empty ack frame paced at SEND_INTERVAL_MIN, not
        // the 3 s heartbeat. Gated on `agent_seen` (never emit before the peer's
        // AGENT_FORWARD, RFC 0001).
        let agent_out_pending =
            agent.is_some() && agent_seen && !agent_stream.pending().is_empty();

        let timeout = if conn.has_remote() {
            let mut deadline = last_send + sync::HEARTBEAT_INTERVAL;
            if leg.held.is_held() {
                deadline = deadline.min(last_send + conn.rto());
            }
            if agent_out_pending {
                deadline = deadline.min(last_agent_send + SEND_INTERVAL_MIN);
            }
            // Wake when the next pending echo ack matures, so a static screen
            // still delivers the ack the client's predictions wait on. NOT
            // while a frame is held: `echo.update` is skipped then (below), so
            // a due entry would stay due and make this wait 0 on every
            // iteration — a spin until the client acks, for ever if it has
            // vanished (posh#295). The held frame's RTO wakes the loop, and
            // the entry matures the iteration after the ack.
            if !leg.held.is_held() {
                if let Some(wait) = echo.wait_time(now) {
                    deadline = deadline.min(now + wait);
                }
            }
            // RFC 0011 §5: wake in time for the agent mux's fresh sends and
            // RTO retransmissions even with no fd activity.
            if let Some(d) = agent_mux.as_ref().and_then(|m| m.next_deadline(conn.rto())) {
                deadline = deadline.min(d.max(now));
            }
            deadline.saturating_sub(now).min(1000) as i32
        } else {
            // Defensive only: `has_remote()` is pinned at first contact (during
            // the handshake `recv`) and never cleared — mosh-style, the peer's
            // address is remembered across silence, so a roamed peer still reads
            // as reachable and is recovered by resending to that last-known
            // address on the RTO (the `roam` test exercises exactly this via
            // dropped datagrams, not a false `has_remote()`). This branch is thus
            // effectively unreachable after the handshake; the 1000ms cap just
            // keeps the loop cycling if it ever is.
            1000
        };

        let mut fds = vec![util::pollfd(conn.raw_fd(), libc::POLLIN)];
        let mut link_events = libc::POLLIN;
        if !leg.link.write.is_empty() {
            link_events |= libc::POLLOUT;
        }
        fds.push(util::pollfd(leg.fd(), link_events));
        // Agent-forwarding fds (FDR 0004): the listener then each open channel, in
        // `AgentEndpoint::pollfds` order. `agent_fd_base` is the index of the
        // first; `usize::MAX` when forwarding is inactive. Lifted from `server.rs`.
        let (agent_fd_base, agent_fd_count) = match &agent {
            Some(ep) => {
                let agent_fds = ep.pollfds();
                let base = fds.len();
                fds.extend_from_slice(&agent_fds);
                (base, agent_fds.len())
            }
            None => (usize::MAX, 0),
        };

        match util::poll(&mut fds, timeout) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
        let now = util::now_ms();
        if network_tmout_ms > 0 && now.saturating_sub(last_heard) >= network_tmout_ms {
            util::log_write(
                "info",
                "relay ending: POSH_SERVER_NETWORK_TMOUT elapsed without a client datagram",
            );
            return Ok(());
        }
        // Mature the echo ack FIRST, so everything sent this iteration (a
        // forwarded frame, an empty) carries it; if it advanced and no frame
        // carries it, an empty ack goes out below — the client's predictions
        // can be validated even when the screen did not change. NOT while a
        // frame is outstanding (server_loop's force-ack guard): the client
        // culls against its last APPLIED screen, and a matured ack racing a
        // lost/held echo-bearing frame would judge correct predictions
        // "contradicted" against a pre-echo screen. Held entries keep aging
        // and mature the iteration after the frame is acked.
        let mut echo_advanced = if leg.held.is_held() { false } else { echo.update(now) };

        // --- UDP client -> daemon ---
        let mut winding_down = false;
        if fds[0].revents & (libc::POLLIN | err_events) != 0 {
            loop {
                match conn.recv() {
                    Ok(Some(payload)) => {
                        let Ok(frag) = sync::Fragment::from_bytes(&payload) else {
                            continue;
                        };
                        let Some(assembled) = assembly.add(frag) else {
                            continue;
                        };
                        // RFC 0011 §2/§3.2 (enveloped mode only): a malformed
                        // envelope or a foreign channel discards the
                        // instruction, never the connection. Admitted
                        // instructions dispatch by channel kind.
                        let Some((chan, message)) =
                            channel::open_any_instruction(enveloped, &assembled)
                        else {
                            util::log_write(
                                "warn",
                                "discarded instruction: bad envelope or foreign channel",
                            );
                            continue;
                        };
                        if chan.kind() == channel::KIND_AGENT {
                            // RFC 0011 §5: an agent-channel instruction —
                            // relay-terminated like the caps it replaces
                            // (never forwarded to the daemon).
                            last_heard = now;
                            if let Some(mux) = agent_mux.as_mut() {
                                let recs = mux.on_instruction(chan, message);
                                if let Some(ep) = agent.as_mut() {
                                    ep.apply_records(&recs);
                                }
                            }
                            continue;
                        }
                        if chan != channel::SESSION_CHANNEL {
                            // M2 mux session ordinals (>= 2) are not this
                            // single-session relay's traffic — ignore.
                            continue;
                        }
                        let Ok(msg) = ClientMessage::decode(message) else {
                            continue;
                        };
                        last_heard = now;
                        // RFC 0013 introspection requests: per-message.
                        peer_wants_ident =
                            caps::find(&msg.caps, caps::CAP_SERVER_IDENT).is_some();
                        peer_wants_diag = caps::find(&msg.caps, caps::CAP_DIAG).is_some();
                        peer_wants_state =
                            caps::find(&msg.caps, caps::CAP_SERVER_STATE).is_some();
                        // RFC 0014 §3: forward the roaming client's unsolicited
                        // introspection entries to the daemon UNCHANGED, as a
                        // `Tag::ClientCaps` table, exactly when they ride a
                        // message — the client's own cadence bounds the cost and
                        // the daemon retains the ORIGINATING client's record.
                        let forwarded = forwarded_client_caps(&msg.caps);
                        if !forwarded.is_empty() {
                            ipc::append_frame(
                                &mut leg.link.write,
                                Tag::ClientCaps,
                                &caps::encode_table(&forwarded),
                            );
                        }
                        // Agent forwarding (FDR 0004, Task 3.2): consume the peer's
                        // relay-TERMINATED agent caps into the stream + endpoint,
                        // lifted verbatim from `server.rs`. AGENT_FORWARD latches
                        // `agent_seen` (gates our own AGENT_DATA/ACK); AGENT_DATA
                        // chunks feed the inbox -> decoder -> channel writes;
                        // AGENT_ACK drains our outbox. A decoder error tears the
                        // endpoint down (a corrupt authenticated stream is
                        // unrecoverable). These caps NEVER go to the daemon.
                        // BASELINE ONLY: ids 6/7/8 are retired on enveloped
                        // connections (RFC 0011 §7) — agent traffic arrived on
                        // its own channels above.
                        if let Some(ep) = agent.as_mut().filter(|_| !enveloped) {
                            if caps::find(&msg.caps, caps::CAP_AGENT_FORWARD).is_some() {
                                agent_seen = true;
                            }
                            let mut decode_failed = false;
                            for cap in caps::find_all(&msg.caps, caps::CAP_AGENT_DATA) {
                                let Ok((offset, bytes)) = caps::decode_agent_data(&cap.payload)
                                else {
                                    decode_failed = true;
                                    break;
                                };
                                match agent_stream.recv(offset, bytes) {
                                    Ok(records) => ep.apply_records(&records),
                                    Err(_) => {
                                        decode_failed = true;
                                        break;
                                    }
                                }
                            }
                            if let Some(cap) = caps::find(&msg.caps, caps::CAP_AGENT_ACK) {
                                if let Ok(upto) = caps::decode_agent_ack(&cap.payload) {
                                    agent_stream.ack(upto);
                                }
                            }
                            if decode_failed {
                                agent = None; // drop the endpoint + channels
                                agent_seen = false;
                            }
                        }
                        // Resize -> Tag::Resize (mirror handle_client_message).
                        if msg.rows > 0 && msg.cols > 0 && (msg.rows, msg.cols) != client_size {
                            client_size = (msg.rows, msg.cols);
                            ipc::append_frame(
                                &mut leg.link.write,
                                Tag::Resize,
                                &ipc::encode_resize(msg.rows, msg.cols),
                            );
                        }
                        // New input bytes -> Tag::Input. Idempotent under the
                        // cumulative retransmit stream via InputInbox.
                        if let Some(new_input) = inbox.accept(msg.input_base, &msg.input) {
                            ipc::append_frame(&mut leg.link.write, Tag::Input, new_input);
                            // Handed to the daemon now: it matures into an
                            // echo ack ECHO_TIMEOUT from here.
                            echo.record(inbox.next_offset(), now);
                        }
                        // Cumulative frame ack / resync: release the held frame
                        // the client confirms and forward a Tag::FrameAck so the
                        // daemon moves its diff base (RESYNC: drops it, next frame
                        // is a recovering Full; the diverged held frame goes too).
                        let resync = msg.flags & sync::CLIENT_FLAG_RESYNC != 0;
                        leg.forward_ack(msg.acked_frame, resync);
                        // FDR 0008 escape-to-shell (posh#178): bridge the
                        // client's CLIENT_FLAG_ESCAPE to the daemon's Tag::Shell
                        // — the daemon (not the relay) owns the overlay in the
                        // single-model architecture. The daemon's overlay.is_none()
                        // guard makes a repeat idempotent.
                        if msg.flags & sync::CLIENT_FLAG_ESCAPE != 0 {
                            ipc::append_frame(&mut leg.link.write, Tag::Shell, b"");
                        }
                        // Client quit (mosh Ctrl-^ .): FDR 0011 durable sessions
                        // -> Tag::Detach (leave the session running); explicit
                        // kill stays a palette-only action. Then wind the relay
                        // down.
                        if msg.flags & sync::CLIENT_FLAG_SHUTDOWN != 0 {
                            ipc::append_frame(&mut leg.link.write, Tag::Detach, b"");
                            winding_down = true;
                        }
                    }
                    Ok(None) => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
        }

        // Agent-forwarding sockets (FDR 0004, Task 3.2): accept new connections
        // and read agent-client bytes, framing both as records onto the outbound
        // stream. `read_channels` scans every channel, so any signalled agent fd
        // drives it. Lifted from `server.rs`; the records ride out as CAP_AGENT_*
        // on the relay's frames (never to the daemon).
        if agent_fd_base != usize::MAX {
            if let Some(ep) = agent.as_mut() {
                let agent_revents = (agent_fd_base..agent_fd_base + agent_fd_count)
                    .any(|i| fds[i].revents & (libc::POLLIN | err_events) != 0);
                if agent_revents {
                    match agent_mux.as_mut() {
                        // Enveloped (RFC 0011 §5): accepts open agent
                        // channels, reads queue onto their outboxes; the
                        // drain below ships them this iteration, after the
                        // session sends (§4.1).
                        Some(mux) => {
                            mux.queue_records(&ep.accept_pending());
                            mux.queue_records(&ep.read_channels());
                        }
                        None => {
                            for rec in ep.accept_pending() {
                                agent_stream.send(&rec);
                            }
                            for rec in ep.read_channels() {
                                agent_stream.send(&rec);
                            }
                        }
                    }
                }
            }
        }

        // RFC 0013: this iteration's introspection extras, computed once
        // (post client-recv, so the request flags are fresh) and stamped
        // onto forwarded frames AND the empty sends below — busy screens
        // suppress empties, so frames must carry them too. The diag is the
        // relay's own transport state (no Terminal/producer here): held
        // count, forwarded frame number, and the agent endpoint's block.
        let intro_caps = crate::remote::server::introspection_extras(
            peer_wants_ident,
            &ident_cap,
            peer_wants_diag,
            peer_wants_state,
            &caps::ServerDiag {
                current_num: last_frame_num,
                acked_num: last_frame_num.saturating_sub(leg.held.is_held() as u64),
                term_gen: 0,
                outstanding: leg.held.is_held() as u32,
                pty_open: true, // the daemon link is open while this loop runs
                pid: std::process::id(),
                agent: agent
                    .as_ref()
                    .map(|ep| ep.diag(agent_stream.sent_bytes(), agent_stream.queued_bytes())),
            },
        );

        // --- daemon -> UDP client ---
        // FDR 0012 §3.1: a daemon Tag::Switch captured here, re-homed AFTER
        // the read match so link is not replaced mid-iteration. Unlike the
        // mux path there is no client target-update notice: a relay is
        // single-session and dies with its attach, so there is no reconnect
        // to survive.
        let mut switch_to: Option<Vec<u8>> = None;
        if fds[1].revents & libc::POLLIN != 0 {
            match leg.link.read.read_from(leg.fd()) {
                Ok(0) => return Ok(()), // daemon closed the socket
                Ok(_) => loop {
                    match leg.link.read.next() {
                        Ok(Some(frame)) => match frame.tag {
                            Tag::Frame => {
                                let daemon_frame = ServerFrame::decode(&frame.payload)?;
                                frame_flags = daemon_frame.flags & CARRIED_FLAGS;
                                echo_advanced = false; // this frame carries the ack
                                forward_daemon_frame(
                                    daemon_frame,
                                    &mut conn,
                                    &mut fragmenter,
                                    leg.link.frame_offset,
                                    &inbox,
                                    echo.ack(),
                                    &mut agent_stream,
                                    agent_seen,
                                    agent.is_some(),
                                    &intro_caps,
                                    &mut leg.held,
                                    &mut last_frame_num,
                                    &mut last_send,
                                    &mut last_agent_send,
                                    now,
                                    enveloped,
                                );
                            }
                            Tag::ExitCause => {
                                // posh#194: why the session is ending, ahead of
                                // Exit; forwarded on the shutdown frame.
                                exit_cause = caps::decode_exit_cause(&frame.payload);
                            }
                            Tag::Exit => {
                                // Session over: tell the UDP client and wind down.
                                let code = ipc::decode_exit(&frame.payload);
                                send_shutdown(
                                    &mut conn,
                                    &mut fragmenter,
                                    &inbox,
                                    echo.ack(),
                                    last_frame_num,
                                    code,
                                    exit_cause,
                                    enveloped,
                                );
                                return Ok(());
                            }
                            // Path selection (`run`/`first_daemon_record`) already
                            // routed a frames-off daemon to the legacy fallback on
                            // its FIRST record, so reaching relay_loop means the
                            // daemon committed to frames. A `Tag::Output` here is
                            // therefore an unexpected mid-stream regression (a
                            // producer never un-forms); log and ignore it.
                            Tag::Output => util::log_write(
                                "warn",
                                "relay received an unexpected mid-stream Tag::Output \
                                 (daemon frame production regressed)",
                            ),
                            Tag::Switch => {
                                // FDR 0012 §3.1: the daemon routed a switch to
                                // this viewport. Capture and re-home after the
                                // read match; a malformed payload is ignored.
                                if ipc::decode_switch_target(&frame.payload).is_some() {
                                    switch_to = Some(frame.payload.clone());
                                }
                                break; // stop reading the OLD link; it is about to be replaced
                            }
                            _ => {}
                        },
                        Ok(None) => break,
                        Err(e) => return Err(e),
                    }
                },
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e)
                    if e.kind() == std::io::ErrorKind::ConnectionReset
                        || e.kind() == std::io::ErrorKind::BrokenPipe =>
                {
                    return Ok(());
                }
                Err(e) => return Err(e.into()),
            }
        }

        // FDR 0012 §3.1 re-home: replace the daemon leg wholesale — a fresh
        // link to the switch target ABOVE the client's ceiling (so the new
        // session's low numbers rewrap above applied_num), re-Init'd with
        // the retained caps. The viewport side (inbox, echo, flags,
        // last_frame_num) is untouched by construction. A failed connect
        // ends the relay (the client falls back / exits).
        if let Some(payload) = switch_to {
            let (group, session) =
                ipc::decode_switch_target(&payload).expect("validated above");
            match connect_switch(&group, &session)
                .and_then(|stream| DaemonLeg::link(stream, last_frame_num, client_size, &content))
            {
                Ok(new_leg) => {
                    leg = new_leg;
                    util::log_write(
                        "info",
                        &format!("relay retargeted to {group}/{session}"),
                    );
                }
                Err(e) => {
                    util::log_write("warn", &format!("relay switch target unreachable: {e}"));
                    return Ok(());
                }
            }
        }

        // Flush queued writes toward the daemon. Deliberately NOT gated on
        // POLLOUT (that flag is only ARMED when the buffer was non-empty at
        // poll setup): bytes appended THIS iteration must get their flush
        // attempt now, or the backpressure restamp below would fire on
        // ordinary one-cycle write latency during steady typing and the echo
        // ack would never mature — stalling exactly the prediction
        // retirement it exists to time. The socket is non-blocking;
        // WouldBlock leaves the remainder buffered (that IS backpressure)
        // and POLLOUT wakes the loop to finish.
        if !leg.link.write.is_empty() {
            match (&leg.link.stream).write(&leg.link.write) {
                Ok(n) => {
                    leg.link.write.drain(..n);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e)
                    if e.kind() == std::io::ErrorKind::ConnectionReset
                        || e.kind() == std::io::ErrorKind::BrokenPipe =>
                {
                    return Ok(());
                }
                Err(e) => return Err(e.into()),
            }
        }
        // GENUINE daemon backpressure: input still sitting in `link.write`
        // after the flush attempt has not reached the shell, so its echo
        // grace period cannot have begun — restart the pending entries'
        // clocks (they mature ECHO_TIMEOUT after the buffer last drained).
        if !leg.link.write.is_empty() {
            echo.restamp_pending(now);
        }

        // The periodic-send decision (see `periodic_send`): retransmit + heartbeat
        // run on `last_send` (the frame-reliability clock); the agent-output carrier
        // runs on its OWN `last_agent_send` clock so a continuously-pending agent
        // stream can never starve the RTO retransmit. Every empty frame carries the
        // current agent caps (Task 3.2) so AGENT_FORWARD stays advertised and pending
        // AGENT_DATA/ACK flow even while the screen is idle. A fresh daemon frame this
        // iteration already stamped both clocks to `now`.
        let mut out_agent_caps =
            agent_caps(&mut agent_stream, agent_seen, agent.is_some(), enveloped);
        // RFC 0013: idle screens deliver the introspection extras on the
        // empty sends (the busy-screen path stamped them on frames above).
        out_agent_caps.extend(intro_caps.iter().cloned());
        if conn.has_remote() {
            // Recompute the pending flag LIVE here (like `held.is_held()`), not from
            // the pre-poll snapshot used to size the timeout: this iteration's
            // agent-socket reads (`accept_pending`/`read_channels` above) may have
            // enqueued bytes since, and gating the carrier on the stale snapshot
            // would defer them a full loop. `agent_stream.pending()` reflects them.
            let carrier_pending =
                agent.is_some() && agent_seen && !agent_stream.pending().is_empty();
            let due = periodic_send(
                leg.held.is_held(),
                carrier_pending,
                now,
                last_send,
                last_agent_send,
                conn.rto(),
            );
            // A held visible frame's pre-encoded bytes already carry the agent caps
            // stamped when it was held; fresh agent bytes ride the independent carrier.
            if due.retransmit {
                for bytes in leg.held.frames() {
                    send_payload(&mut conn, &mut fragmenter, bytes, enveloped);
                }
                last_send = now;
            }
            if (due.heartbeat && !due.retransmit) || echo_advanced {
                // A matured echo ack rides an empty at once (server_loop's
                // `force_ack`) — even beside a retransmit, whose held bytes
                // were encoded with the older ack.
                send_empty(
                    &mut conn,
                    &mut fragmenter,
                    &inbox,
                    echo.ack(),
                    frame_flags,
                    last_frame_num,
                    &out_agent_caps,
                    enveloped,
                );
                // `last_send` is ALSO the held-frame retransmit clock
                // (periodic_send), so an echo-only empty must not restamp it:
                // steady typing matures an ack every ECHO_TIMEOUT — faster
                // than any RTO — and would starve a lost frame's retransmit
                // for as long as the typing continues (the same shared-clock
                // starvation `last_agent_send` exists to prevent).
                if due.heartbeat && !due.retransmit {
                    last_send = now;
                }
                // The empty did carry the current agent caps, so the carrier
                // need not repeat them this iteration.
                last_agent_send = now;
            }
            // The carrier fires even while a visible frame is held or being
            // retransmitted (the held frame's bytes can't carry FRESH agent caps),
            // and advances `last_agent_send` only — never `last_send`. An
            // echo/heartbeat empty this iteration already carried the same
            // caps (it restamped `last_agent_send` above), so recompute the
            // carrier's dueness rather than double-sending the same tail.
            if due.agent_carrier && now.saturating_sub(last_agent_send) >= SEND_INTERVAL_MIN {
                send_empty(
                    &mut conn,
                    &mut fragmenter,
                    &inbox,
                    echo.ack(),
                    frame_flags,
                    last_frame_num,
                    &out_agent_caps,
                    enveloped,
                );
                last_agent_send = now;
            }
            // RFC 0011 §4.1 sender discipline: the agent mux's instructions
            // drain AFTER this iteration's session sends (frame forward /
            // retransmit / heartbeat above) — fresh channel data at once,
            // unacked tails on the RTO. Baseline mode has no mux (inert).
            for (chan, payload) in crate::remote::agent::iteration_sends(
                None,
                agent_mux.as_mut(),
                now,
                conn.rto(),
            ) {
                send_on_channel(&mut conn, &mut fragmenter, chan, &payload, enveloped);
            }
        }

        if winding_down {
            // Push the queued Tag::Detach to the daemon (best-effort), then tell
            // the UDP client the transport is over.
            let _ = util::write_all_retry(leg.fd(), &leg.link.write, 100);
            send_shutdown(
                &mut conn,
                &mut fragmenter,
                &inbox,
                echo.ack(),
                last_frame_num,
                None,
                None,
                enveloped,
            );
            return Ok(());
        }

        if fds[1].revents & err_events != 0 {
            return Ok(());
        }
    }
}

/// Forward one daemon `Tag::Frame` to the UDP client: re-wrap it with the relay's
/// own input/echo acks (the daemon sends 0), stamp the relay-terminated agent
/// caps (Task 3.2, RFC 0008 §4) onto the daemon's already-`own_table`d caps, hold
/// it as the O(1) retransmit buffer (it supersedes any prior unacked frame — the
/// daemon anchored it at the client's acked base, RFC 0008 §3), and send it now
/// when the peer is reachable (while roamed away we keep holding; the retransmit
/// tick delivers the latest on return). A fresh frame carries the current agent
/// caps, so it stamps BOTH the reliability and agent-carrier clocks. Shared by the
/// steady loop and the pre-loop first-frame replay (which the path selection in
/// `run` consumed off the daemon link).
///
/// input_ack is the relay's own received-input offset; `echo_ack` is the
/// matured echo ack (`EchoAck`, mosh ECHO_TIMEOUT) the loop maintains — input
/// counts as echoed into the screen only once it has been with the daemon for
/// the grace period. It used to mirror input_ack (the pre-FDR-0006 "no
/// optimistic-echo client" shortcut): acking input as echoed the instant it
/// arrived retired optimistic predictions BEFORE the frame carried the echo,
/// snapping the cursor back to its pre-echo position until the real echo
/// frame landed — the lingering-offset shape on a slow link.
#[allow(clippy::too_many_arguments)]
fn forward_daemon_frame(
    daemon_frame: ServerFrame,
    conn: &mut Connection,
    fragmenter: &mut Fragmenter,
    frame_offset: u64,
    inbox: &InputInbox,
    echo_ack: u64,
    // `&mut` for the posh#142 send counters; see `agent_caps`.
    agent_stream: &mut AgentStream,
    agent_seen: bool,
    has_agent: bool,
    // RFC 0013: this iteration's introspection extras (ident/state while
    // requested) — stamped here because a busy screen suppresses the empty
    // sends that would otherwise carry them.
    intro: &[Cap],
    held: &mut HeldFrame,
    last_frame_num: &mut u64,
    last_send: &mut u64,
    last_agent_send: &mut u64,
    now: u64,
    enveloped: bool,
) {
    let mut out = rewrap(daemon_frame, frame_offset, inbox.next_offset(), echo_ack);
    out.caps.extend(agent_caps(agent_stream, agent_seen, has_agent, enveloped));
    out.caps.extend(intro.iter().cloned());
    *last_frame_num = out.frame_num;
    let scrollback = is_scrollback_frame(&out);
    let bytes = out.encode();
    if conn.has_remote() {
        send_payload(conn, fragmenter, &bytes, enveloped);
        *last_send = now;
        *last_agent_send = now;
    }
    held.hold(out.frame_num, bytes, scrollback);
}

/// Send the UDP client an Empty heartbeat / ack frame carrying the current input
/// acks (RFC 0008 §3) plus any relay-terminated agent caps (`extras`, Task 3.2):
/// on a static screen it advances the client's `input_ack`, signals peer-liveness,
/// and ferries pending AGENT_DATA/ACK when no visible frame is flowing. Reuses
/// `frame_num` (the last forwarded number) — an Empty body advances no apply
/// state, so the client reads the fresher acks/caps without disturbing its screen.
/// Mirrors `server.rs`'s heartbeat empty-frame path. The caller has already
/// confirmed a reachable peer.
#[allow(clippy::too_many_arguments)]
fn send_empty(
    conn: &mut Connection,
    fragmenter: &mut Fragmenter,
    inbox: &InputInbox,
    echo_ack: u64,
    // The last daemon frame's FLAG_ECHO (FDR 0006): the client reads the
    // optimistic-echo gate off EVERY frame's flags, so an Empty with a bare
    // 0 would flip the gate off between visible frames.
    flags: u8,
    frame_num: u64,
    extras: &[Cap],
    enveloped: bool,
) {
    let frame = ServerFrame {
        flags,
        caps: caps::own_table(extras),
        frame_num,
        input_ack: inbox.next_offset(),
        echo_ack,
        body: FrameBody::Empty,
    };
    send_payload(conn, fragmenter, &frame.encode(), enveloped);
}

/// Send the UDP client a final `FLAG_SHUTDOWN` frame (Empty body), carrying the
/// exit-status and exit-cause caps when the daemon reported them. Reuses
/// `frame_num` (the last forwarded number) — an Empty body advances no apply
/// state, so the client accepts it as the quit signal.
#[allow(clippy::too_many_arguments)]
fn send_shutdown(
    conn: &mut Connection,
    fragmenter: &mut Fragmenter,
    inbox: &InputInbox,
    echo_ack: u64,
    frame_num: u64,
    exit_code: Option<i32>,
    exit_cause: Option<caps::SessionEnd>,
    enveloped: bool,
) {
    if !conn.has_remote() {
        return;
    }
    let frame = ServerFrame {
        flags: FLAG_SHUTDOWN,
        caps: caps::own_table(&shutdown_caps(exit_code, exit_cause)),
        frame_num,
        input_ack: inbox.next_offset(),
        echo_ack,
        body: FrameBody::Empty,
    };
    send_payload(conn, fragmenter, &frame.encode(), enveloped);
}

/// The shutdown frame's extras: `EXIT_STATUS` (RFC 0001 §3) and, when the
/// daemon said why, `EXIT_CAUSE` (posh#194). Shared with the M2 bridge.
pub(crate) fn shutdown_caps(exit_code: Option<i32>, exit_cause: Option<caps::SessionEnd>) -> Vec<Cap> {
    let mut extras = Vec::new();
    if let Some(code) = exit_code {
        extras.push(Cap {
            id: caps::CAP_EXIT_STATUS,
            payload: vec![code.clamp(0, 255) as u8],
        });
    }
    if let Some(cause) = exit_cause {
        extras.push(Cap {
            id: caps::CAP_EXIT_CAUSE,
            payload: caps::encode_exit_cause(cause),
        });
    }
    extras
}

/// Which periodic frames the relay loop should emit this iteration.
struct PeriodicSend {
    /// Resend the held (unacked) visible frame; caller restamps `last_send`.
    retransmit: bool,
    /// Send an Empty heartbeat (static screen, nothing pending); caller restamps
    /// `last_send`.
    heartbeat: bool,
    /// Send an Empty carrier ferrying pending agent bytes; caller restamps
    /// `last_agent_send` ONLY.
    agent_carrier: bool,
}

/// Decide the relay's periodic (non-frame-driven) sends, factored out of
/// `relay_loop` so the clock decoupling is unit-testable.
///
/// The retransmit and heartbeat gate on `last_send` (the frame-reliability clock);
/// the agent carrier gates on its OWN `last_agent_send`. This decoupling is the
/// Task 3.2 code-review fix: on a SHARED clock, `SEND_INTERVAL_MIN` (20ms) <
/// `MIN_RTO` (50ms) would let a continuously-pending agent stream reset the clock
/// every 20ms and keep the `>= rto` retransmit gate from ever tripping — a lost
/// visible frame would never retransmit while agent bytes flow. `server.rs` avoids
/// this differently (its force-ack is gated behind "no outstanding frame" and its
/// retransmit re-encodes fresh caps, so it needs no separate carrier); the relay's
/// pre-encoded held bytes can't carry FRESH agent caps, so it needs the carrier —
/// on the independent clock. Retransmit and carrier may both be due in one
/// iteration (a lost frame plus freshly-pending agent bytes); that is correct — the
/// retransmit replays the held bytes and the carrier ferries the new agent caps.
fn periodic_send(
    held: bool,
    agent_out_pending: bool,
    now: u64,
    last_send: u64,
    last_agent_send: u64,
    rto: u64,
) -> PeriodicSend {
    PeriodicSend {
        retransmit: held && now.saturating_sub(last_send) >= rto,
        heartbeat: !held
            && !agent_out_pending
            && now.saturating_sub(last_send) >= sync::HEARTBEAT_INTERVAL,
        agent_carrier: agent_out_pending
            && now.saturating_sub(last_agent_send) >= SEND_INTERVAL_MIN,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use posh_term::Terminal;

    use crate::remote::caps::{
        CAP_AGENT_ACK, CAP_AGENT_DATA, CAP_AGENT_FORWARD, CAP_LOSSY, CAP_MORPH,
        CAP_PROTOCOL_VERSION, CAP_SCROLLBACK,
    };
    use crate::remote::crypto::Key;
    use crate::remote::datagram::Family;
    use crate::remote::display::Snapshot;
    use crate::remote::framesync::{ApplyOutcome, FrameApplier, FrameProducer, FrameSync};
    use crate::remote::sync::{AgentRecord, InputOutbox, RecordKind};
    use crate::util::now_ms;

    /// The switch connector for drives that never switch.
    fn no_switch(_group: &str, _session: &str) -> Result<UnixStream> {
        Err(util::Error::from("no switch target in this test"))
    }

    // ---- pure re-wrap / cap-handshake helpers ------------------------------

    #[test]
    fn content_caps_forwards_content_and_drops_agent_caps() {
        let advertised = vec![
            Cap {
                id: CAP_SCROLLBACK,
                payload: vec![0],
            },
            Cap {
                id: CAP_AGENT_FORWARD, // relay-terminated (3.2): must NOT forward
                payload: vec![],
            },
            Cap {
                id: CAP_MORPH,
                payload: vec![],
            },
        ];
        let content = content_caps(&advertised);
        assert!(caps::find(&content, CAP_SCROLLBACK).is_some());
        assert!(caps::find(&content, CAP_MORPH).is_some());
        assert!(
            caps::find(&content, CAP_AGENT_FORWARD).is_none(),
            "agent caps are relay-terminated, never forwarded to the daemon"
        );
    }

    #[test]
    fn init_payload_advertises_lossy_size_and_content() {
        let content = content_caps(&[Cap {
            id: CAP_SCROLLBACK,
            payload: vec![0],
        }]);
        let payload = init_payload(30, 100, &content);
        assert_eq!(ipc::decode_resize(&payload[..4]).unwrap(), (30, 100));
        let (table, _) = caps::decode_table(&payload[4..]).unwrap();
        assert!(
            caps::find(&table, CAP_LOSSY).is_some(),
            "the relay must opt the daemon client into lossy mode"
        );
        assert!(caps::find(&table, CAP_PROTOCOL_VERSION).is_some());
        assert!(caps::find(&table, CAP_SCROLLBACK).is_some());
    }

    /// posh#194: the shutdown frame's extras carry the status only when the
    /// daemon reported one, and the cause only when it said why — each
    /// absent entry means "unknown" to the client, never a made-up value.
    #[test]
    fn shutdown_caps_carry_status_and_cause_only_when_known() {
        assert!(shutdown_caps(None, None).is_empty());
        let both = shutdown_caps(Some(300), Some(caps::SessionEnd::Killed));
        assert_eq!(caps::find(&both, caps::CAP_EXIT_STATUS).unwrap().payload, vec![255], "clamped");
        assert_eq!(
            caps::decode_exit_cause(&caps::find(&both, caps::CAP_EXIT_CAUSE).unwrap().payload),
            Some(caps::SessionEnd::Killed)
        );
        let status_only = shutdown_caps(Some(1), None);
        assert!(caps::find(&status_only, caps::CAP_EXIT_CAUSE).is_none());
    }

    #[test]
    fn rewrap_forwards_body_and_rewrites_header() {
        let daemon = ServerFrame {
            flags: FLAG_SHUTDOWN,
            caps: caps::own_table(&[]),
            frame_num: 5,
            input_ack: 0,
            echo_ack: 0,
            body: FrameBody::Full(b"dump".to_vec()),
        };
        let out = rewrap(daemon.clone(), 0, 7, 7);
        assert_eq!(out.frame_num, 5, "phase-3 offset is 0");
        assert_eq!(out.input_ack, 7, "the relay stamps its own input ack");
        assert_eq!(out.echo_ack, 7);
        assert_eq!(out.flags, daemon.flags, "daemon flags forwarded verbatim");
        assert_eq!(out.body, daemon.body, "the daemon body is forwarded as-is");
        // The retarget seam: a swapped daemon's frame_num is offset so the
        // client does not reject a restarted frame_num=1 as stale (FDR 0012).
        assert_eq!(rewrap(daemon, 100, 0, 0).frame_num, 105);
    }

    /// Task 3.3 path selection (RFC 0008 §3): `first_daemon_record` classifies the
    /// daemon's FIRST content record over a real `UnixStream` pair. `Tag::Frame` ⇒
    /// steady relay (the frame is decoded and returned); `Tag::Output` ⇒ the legacy
    /// fallback trigger; a daemon that closes first ⇒ `Closed`. This is the
    /// deterministic guard; the full PTY fallback (spawning `posh attach` +
    /// `server_loop`) needs a real daemon and is covered by `docs/manual-testing.md`.
    #[test]
    fn first_daemon_record_classifies_frame_output_and_close() {
        let new_link = || {
            let (relay_end, daemon_end) = UnixStream::pair().unwrap();
            relay_end.set_nonblocking(true).unwrap();
            let link = DaemonLink {
                stream: relay_end,
                read: FrameBuffer::new(),
                write: Vec::new(),
                frame_offset: 0,
            };
            (link, daemon_end)
        };
        // An UNPEERED conn (no client hello): `has_remote()` is false, so the
        // heartbeat path stays inert and this is a pure classification test.
        let key = Key::random();
        let (mut conn, _port) = Connection::server((63000, 63099), &key, Family::Inet).unwrap();

        // Frames-on daemon: a Tag::Frame first record ⇒ steady relay path.
        let (mut link, daemon_end) = new_link();
        let sf = ServerFrame {
            flags: 0,
            caps: caps::own_table(&[]),
            frame_num: 1,
            input_ack: 0,
            echo_ack: 0,
            body: FrameBody::Full(b"screen".to_vec()),
        };
        let mut rec = Vec::new();
        ipc::append_frame(&mut rec, Tag::Frame, &sf.encode());
        util::write_all_retry(daemon_end.as_raw_fd(), &rec, 1000).unwrap();
        match first_daemon_record(&mut link, &mut conn, false).unwrap() {
            FirstRecord::Frame(f) => assert_eq!(f.frame_num, 1, "the daemon frame is returned"),
            FirstRecord::Output => panic!("expected Frame, got Output"),
            FirstRecord::Closed => panic!("expected Frame, got Closed"),
        }

        // Frames-off / pre-frames daemon: a Tag::Output first record ⇒ fallback.
        let (mut link, daemon_end) = new_link();
        let mut rec = Vec::new();
        ipc::append_frame(&mut rec, Tag::Output, b"raw screen bytes");
        util::write_all_retry(daemon_end.as_raw_fd(), &rec, 1000).unwrap();
        assert!(
            matches!(
                first_daemon_record(&mut link, &mut conn, false).unwrap(),
                FirstRecord::Output
            ),
            "a frames-off daemon's Tag::Output triggers the legacy fallback"
        );

        // Daemon closes before any content ⇒ Closed (relay returns Ok).
        let (mut link, daemon_end) = new_link();
        drop(daemon_end);
        assert!(matches!(
            first_daemon_record(&mut link, &mut conn, false).unwrap(),
            FirstRecord::Closed
        ));
    }

    /// Regression (RFC 0008 §3): a frames-on daemon that hasn't produced output yet
    /// leaves `first_daemon_record` waiting; WITHOUT the heartbeat the UDP client
    /// would hear nothing and trip its 15 s `POSH_CONNECT_TMOUT`, aborting a good
    /// connection to a quiet/slow-starting session. Assert the client hears an Empty
    /// heartbeat during the wait. The first heartbeat fires on the first loop
    /// iteration (before the daemon record is even read), so a Frame available
    /// immediately still yields exactly one heartbeat ahead of it.
    #[test]
    fn first_daemon_record_heartbeats_the_client_during_the_wait() {
        let key = Key::random();
        let (mut relay_conn, port) =
            Connection::server((63200, 63299), &key, Family::Inet).unwrap();
        let addr = format!("127.0.0.1:{port}").parse().unwrap();
        let mut client_conn = Connection::client(addr, &key).unwrap();

        // The client's hello teaches the relay conn the peer address (has_remote()).
        let mut fragmenter = Fragmenter::new();
        let hello = ClientMessage {
            flags: 0,
            caps: vec![],
            acked_frame: 0,
            rows: 24,
            cols: 80,
            input_base: 0,
            input: Vec::new(),
        };
        for frag in fragmenter.make_fragments(&hello.encode(), sync::FRAGMENT_CONTENTS_MAX) {
            client_conn.send(&frag.to_bytes()).unwrap();
        }
        let deadline = now_ms() + 2000;
        loop {
            match relay_conn.recv() {
                Ok(Some(_)) => break,
                _ => {
                    if now_ms() > deadline {
                        panic!("relay never heard the client hello");
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
        assert!(relay_conn.has_remote(), "relay conn peered before the wait");

        // Daemon end: a Tag::Frame available immediately (the heartbeat still
        // precedes the read, so the client hears it first).
        let (relay_end, daemon_end) = UnixStream::pair().unwrap();
        relay_end.set_nonblocking(true).unwrap();
        let mut link = DaemonLink {
            stream: relay_end,
            read: FrameBuffer::new(),
            write: Vec::new(),
            frame_offset: 0,
        };
        let sf = ServerFrame {
            flags: 0,
            caps: caps::own_table(&[]),
            frame_num: 1,
            input_ack: 0,
            echo_ack: 0,
            body: FrameBody::Full(b"screen".to_vec()),
        };
        let mut rec = Vec::new();
        ipc::append_frame(&mut rec, Tag::Frame, &sf.encode());
        util::write_all_retry(daemon_end.as_raw_fd(), &rec, 1000).unwrap();

        match first_daemon_record(&mut link, &mut relay_conn, false).unwrap() {
            FirstRecord::Frame(f) => assert_eq!(f.frame_num, 1),
            _ => panic!("expected Frame"),
        }

        // The client must have received at least one Empty heartbeat.
        let mut assembly = FragmentAssembly::new();
        let mut saw_empty = false;
        let deadline = now_ms() + 2000;
        while now_ms() < deadline && !saw_empty {
            match client_conn.recv() {
                Ok(Some(payload)) => {
                    if let Ok(frag) = sync::Fragment::from_bytes(&payload) {
                        if let Some(assembled) = assembly.add(frag) {
                            if let Ok(frame) = ServerFrame::decode(&assembled) {
                                if matches!(frame.body, FrameBody::Empty) {
                                    saw_empty = true;
                                }
                            }
                        }
                    }
                }
                _ => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        assert!(
            saw_empty,
            "client must hear an Empty heartbeat during the wait (defeats POSH_CONNECT_TMOUT)"
        );
    }

    /// The O(1) supersession invariant (RFC 0008 §3), proven deterministically on
    /// the real buffer the loop uses: `hold` REPLACES (never accumulates), an ack
    /// below the held number keeps it, an ack at/above releases it, and `clear`
    /// (RESYNC) discards unconditionally. This is the authoritative "at most one
    /// held frame" assertion; the roam integration test below shows the same bound
    /// end-to-end (a silent peer + a changing screen never grows the buffer).
    #[test]
    fn held_frame_is_o1_supersede_drop_clear() {
        let mut held = HeldFrame::default();
        assert!(!held.is_held());

        held.hold(1, vec![0xaa], false);
        assert_eq!(held.frame_num(), Some(1));

        // A newer daemon frame SUPERSEDES the older one — still exactly one held.
        held.hold(2, vec![0xbb], false);
        assert_eq!(held.frame_num(), Some(2));
        assert_eq!(held.frames().collect::<Vec<_>>(), vec![&b"\xbb"[..]]);

        // A cumulative ack BELOW the held number keeps it (not yet confirmed).
        held.drop_if_acked(1);
        assert_eq!(held.frame_num(), Some(2), "unconfirmed frame stays held");

        // An ack AT or ABOVE the held number releases it (client has it).
        held.drop_if_acked(5);
        assert!(!held.is_held(), "confirmed frame is dropped");

        // clear() (the RESYNC path) discards the diverged frame unconditionally.
        held.hold(9, vec![0xcc], false);
        held.clear();
        assert!(!held.is_held(), "RESYNC clears the held frame");
    }

    /// posh#181: a scrollback frame threads off the visible frame it follows,
    /// so the buffer keeps ONE of each and resends them visible-first — a lost
    /// visible frame with only its scrollback frame held would leave the
    /// client unable to apply either. Still a fixed bound: each slot replaces.
    #[test]
    fn held_frame_keeps_visible_and_scrollback_pair() {
        let mut held = HeldFrame::default();
        held.hold(3, vec![0xaa], false);
        held.hold(4, vec![0xbb], true);
        assert_eq!(held.frame_num(), Some(4));
        assert_eq!(
            held.frames().collect::<Vec<_>>(),
            vec![&b"\xaa"[..], &b"\xbb"[..]],
            "visible first, then the scrollback frame that threads off it"
        );

        // A newer visible frame supersedes only the visible slot.
        held.hold(5, vec![0xcc], false);
        assert_eq!(held.frames().collect::<Vec<_>>(), vec![&b"\xcc"[..], &b"\xbb"[..]]);
        // A newer scrollback frame supersedes only the scrollback slot.
        held.hold(6, vec![0xdd], true);
        assert_eq!(held.frames().collect::<Vec<_>>(), vec![&b"\xcc"[..], &b"\xdd"[..]]);

        // The cumulative ack releases each slot independently.
        held.drop_if_acked(5);
        assert_eq!(held.frames().collect::<Vec<_>>(), vec![&b"\xdd"[..]]);
        held.drop_if_acked(6);
        assert!(!held.is_held());

        // RESYNC clears both.
        held.hold(7, vec![0xee], false);
        held.hold(8, vec![0xff], true);
        held.clear();
        assert!(!held.is_held(), "RESYNC clears both slots");
    }

    /// The Task 3.2 anti-starvation invariant: a held (lost) visible frame plus a
    /// continuously-pending agent stream. On a SHARED clock the 20ms agent carrier
    /// (`SEND_INTERVAL_MIN` < the 50ms `rto`) would keep resetting the clock so the
    /// retransmit gate never trips. With the decoupled `last_agent_send`, the
    /// retransmit is due the instant `now - last_send >= rto`, no matter how
    /// recently the carrier fired.
    #[test]
    fn agent_carrier_never_starves_the_rto_retransmit() {
        let rto = 50u64;
        let last_send = 0u64; // the held frame was last sent at t=0
        let mut last_agent_send = 0u64;
        let mut retransmit_at = None;
        // Step every 10ms; the agent carrier fires whenever due (every 20ms),
        // advancing only ITS clock — exactly the shared-clock starvation trigger.
        let mut t = 0u64;
        while t <= 60 {
            let due = periodic_send(
                /* held */ true, /* agent_out_pending */ true, t, last_send,
                last_agent_send, rto,
            );
            if due.agent_carrier {
                last_agent_send = t;
            }
            if due.retransmit {
                retransmit_at = Some(t);
                break;
            }
            t += 10;
        }
        assert_eq!(
            retransmit_at,
            Some(50),
            "the held frame retransmits at ~rto even while the agent carrier fires \
             every SEND_INTERVAL_MIN"
        );
    }

    /// Retransmit and heartbeat gate on `last_send`; the carrier gates on its own
    /// clock. The heartbeat and carrier are mutually exclusive on the pending state,
    /// and the retransmit ignores `last_agent_send` entirely.
    #[test]
    fn periodic_send_clocks_are_decoupled() {
        // A held frame past the rto retransmits even though the carrier fired just
        // 1ms ago (last_agent_send=99) — the retransmit gate ignores that clock.
        let due = periodic_send(true, true, 100, 0, 99, 50);
        assert!(due.retransmit, "held frame past rto retransmits");
        assert!(
            !due.agent_carrier,
            "carrier not due 1ms after firing — yet the retransmit above still is"
        );
        assert!(!due.heartbeat, "no heartbeat while a frame is held");

        // Pending agent bytes ⇒ carrier due, heartbeat suppressed.
        let due = periodic_send(false, true, 10_000, 0, 0, 50);
        assert!(due.agent_carrier);
        assert!(!due.heartbeat);
        assert!(!due.retransmit, "nothing held ⇒ nothing to retransmit");

        // Static screen, no agent bytes, past the heartbeat interval ⇒ heartbeat.
        let due = periodic_send(false, false, sync::HEARTBEAT_INTERVAL + 1, 0, 0, 50);
        assert!(due.heartbeat);
        assert!(!due.agent_carrier);

        // A recently-sent held frame (within rto) does NOT retransmit yet.
        let due = periodic_send(true, false, 10, 0, 0, 50);
        assert!(!due.retransmit, "held frame within rto waits");
    }

    // ---- integration: real relay_loop + synthetic daemon + synthetic client -

    /// Fill a screen so a later small append diffs as a clear win (a `Diff`, not
    /// a `Full`) — the same fixture the daemon/client frame tests use.
    fn fill_screen(term: &mut Terminal) {
        term.process(b"\x1b[2J\x1b[H");
        for i in 0..18u8 {
            term.process(format!("relay line {i:02} content\r\n").as_bytes());
        }
    }

    /// Encode one lossy-daemon visible frame (NOT self-acked) and write it as a
    /// `Tag::Frame` record onto the daemon end of the socket. Mirrors the real
    /// daemon's `queue_frame` lossy branch (`session::daemon`).
    fn write_daemon_frame(daemon_end: &UnixStream, prod: &mut FrameProducer, term: &Terminal) {
        prod.advance_visible(
            term.dump_vt(),
            Snapshot::from_term(term),
            term.is_alt_screen(),
            (term.rows(), term.cols()),
            0,
        );
        let body = prod.encode_visible(false);
        let frame_num = prod.current_num();
        let bytes = ServerFrame {
            flags: 0,
            caps: caps::own_table(&[]),
            frame_num,
            input_ack: 0,
            echo_ack: 0,
            body,
        }
        .encode();
        let mut rec = Vec::new();
        ipc::append_frame(&mut rec, Tag::Frame, &bytes);
        util::write_all_retry(daemon_end.as_raw_fd(), &rec, 1000).unwrap();
        // Lossy: NO self-ack. The base advances only on the relay's FrameAck.
    }

    /// A relay over a fresh loopback pair and daemon socketpair, running
    /// `relay_loop_timed` in a thread that reports `(ended cleanly, polls)`.
    /// The client has made first contact (so the peer is known) and then
    /// says nothing.
    fn idle_relay(
        network_tmout_ms: u64,
    ) -> (
        std::thread::JoinHandle<(bool, u64)>,
        UnixStream,
        crate::remote::datagram::Connection,
    ) {
        let (rows, cols) = (24u16, 80u16);
        let key = Key::random();
        let (relay_conn, port) = Connection::server((62700, 62799), &key, Family::Inet).unwrap();
        let addr = format!("127.0.0.1:{port}").parse().unwrap();
        let mut client_conn = Connection::client(addr, &key).unwrap();
        let (relay_end, daemon_end) = UnixStream::pair().unwrap();
        relay_end.set_nonblocking(true).unwrap();
        daemon_end.set_nonblocking(true).unwrap();
        let link = DaemonLink {
            stream: relay_end,
            read: FrameBuffer::new(),
            write: Vec::new(),
            frame_offset: 0,
        };
        let relay = std::thread::spawn(move || {
            let mut no_switch = no_switch;
            let r = relay_loop_timed(
                relay_conn,
                link,
                (rows, cols),
                None,
                None,
                false,
                Vec::new(),
                &mut no_switch,
                network_tmout_ms,
            );
            (r.is_ok(), util::poll_calls_on_this_thread())
        });
        let msg = ClientMessage {
            flags: 0,
            caps: caps::own_table(&[]),
            acked_frame: 0,
            rows,
            cols,
            input_base: 0,
            input: Vec::new(),
        };
        let mut fragmenter = Fragmenter::new();
        for frag in fragmenter.make_fragments(&msg.encode(), sync::FRAGMENT_CONTENTS_MAX) {
            client_conn.send(&frag.to_bytes()).unwrap();
        }
        (relay, daemon_end, client_conn)
    }

    /// posh#295 guard: a relay with no traffic wakes a few times a second.
    #[test]
    fn an_idle_relay_wakes_only_a_few_times_a_second() {
        let (relay, daemon_end, _client) = idle_relay(0);
        std::thread::sleep(Duration::from_millis(2000));
        drop(daemon_end);
        let (ok, polls) = relay.join().unwrap();
        assert!(ok);
        assert!(polls < 40, "an idle relay woke {polls} times in ~2 s (posh#295)");
    }

    /// posh#295: with POSH_SERVER_NETWORK_TMOUT set the relay ends after
    /// that long without a client datagram, leaving the daemon link to be
    /// closed (a detach: the session goes on); unset, it waits (the spin
    /// test above holds one for 1.6 s with the daemon still open).
    #[test]
    fn a_relay_ends_after_the_network_timeout_without_a_datagram() {
        let (relay, daemon_end, _client) = idle_relay(1000);
        let started = now_ms();
        while !relay.is_finished() && now_ms() < started + 10_000 {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(relay.is_finished(), "the relay must end by itself");
        let waited = now_ms() - started;
        assert!(
            (900..4000).contains(&waited),
            "ended after {waited} ms, expected about the 1000 ms timeout"
        );
        let (ok, _) = relay.join().unwrap();
        assert!(ok, "a timed-out relay ends cleanly");
        drop(daemon_end);
    }

    /// posh#295: a relay holding a frame its client never acks, after the
    /// client typed once and then vanished, must idle on its RTO and
    /// heartbeat, not spin. The echo ack cannot mature while a frame is held
    /// (`echo.update` is skipped), so its already-due wait must not feed the
    /// poll deadline either, or poll returns at once, forever.
    #[test]
    fn relay_with_a_held_frame_and_a_vanished_client_does_not_spin() {
        let (rows, cols) = (24u16, 80u16);
        let key = Key::random();
        let (relay_conn, port) = Connection::server((62700, 62799), &key, Family::Inet).unwrap();
        let addr = format!("127.0.0.1:{port}").parse().unwrap();
        let mut client_conn = Connection::client(addr, &key).unwrap();

        let (relay_end, daemon_end) = UnixStream::pair().unwrap();
        relay_end.set_nonblocking(true).unwrap();
        daemon_end.set_nonblocking(true).unwrap();
        let link = DaemonLink {
            stream: relay_end,
            read: FrameBuffer::new(),
            write: Vec::new(),
            frame_offset: 0,
        };
        let relay = std::thread::spawn(move || {
            let mut no_switch = no_switch;
            let r = relay_loop(
                relay_conn,
                link,
                (rows, cols),
                None,
                None,
                false,
                Vec::new(),
                &mut no_switch,
            );
            (r.is_ok(), util::poll_calls_on_this_thread())
        });

        // The daemon's frame: the relay forwards and HOLDS it (never acked).
        let mut dterm = Terminal::with_scrollback(rows, cols, 1000);
        fill_screen(&mut dterm);
        let mut dprod = FrameProducer::new(rows, cols);
        write_daemon_frame(&daemon_end, &mut dprod, &dterm);
        std::thread::sleep(Duration::from_millis(100));

        // The client types once (acking nothing), then goes silent.
        let mut outbox = InputOutbox::new();
        outbox.push(b"x");
        let msg = ClientMessage {
            flags: 0,
            caps: caps::own_table(&[]),
            acked_frame: 0,
            rows,
            cols,
            input_base: outbox.base(),
            input: outbox.pending().to_vec(),
        };
        let mut fragmenter = Fragmenter::new();
        for frag in fragmenter.make_fragments(&msg.encode(), sync::FRAGMENT_CONTENTS_MAX) {
            client_conn.send(&frag.to_bytes()).unwrap();
        }

        std::thread::sleep(Duration::from_millis(1500));
        drop(daemon_end); // the daemon closes: the relay returns
        let (ok, polls) = relay.join().unwrap();
        assert!(ok, "the relay ends cleanly when the daemon closes");
        assert!(
            polls < 200,
            "an idle relay woke {polls} times in ~1.6 s: it is spinning (posh#295)"
        );
    }

    /// The Task 3.1a acceptance property. Drives the real `relay_loop` in a
    /// thread between a synthetic DAEMON (a real lossy `FrameProducer` over a
    /// `UnixStream` pair — no self-ack; base advances only on the relay's
    /// forwarded `Tag::FrameAck`) and a synthetic UDP CLIENT (a `Terminal` + a
    /// `FrameSync::DumpDiff` applier + an `InputOutbox` over a `Connection`
    /// loopback pair). Delivers every frame and asserts: the client converges on
    /// the daemon screen across a `Full` then a `Diff`; the client's forwarded
    /// acks advance the daemon base (so frame 2 is a `Diff`, not a repeated
    /// `Full`); typed input reaches the daemon; and the relay Init'd the daemon
    /// as a lossy frame client.
    #[test]
    fn relay_bridges_frames_acks_and_input_over_udp() {
        let (rows, cols) = (24u16, 80u16);

        // UDP loopback transport.
        let key = Key::random();
        let (relay_conn, port) = Connection::server((62700, 62799), &key, Family::Inet).unwrap();
        let addr = format!("127.0.0.1:{port}").parse().unwrap();
        let mut client_conn = Connection::client(addr, &key).unwrap();

        // Daemon socket: the relay owns one end, the test plays the daemon on the
        // other. Both nonblocking so neither side of the test blocks.
        let (relay_end, daemon_end) = UnixStream::pair().unwrap();
        relay_end.set_nonblocking(true).unwrap();
        daemon_end.set_nonblocking(true).unwrap();

        let mut link = DaemonLink {
            stream: relay_end,
            read: FrameBuffer::new(),
            write: Vec::new(),
            frame_offset: 0,
        };
        // The relay would send Init+Resize after connect_or_create; queue them so
        // the daemon side can confirm it was Init'd as a lossy frame client.
        ipc::append_frame(
            &mut link.write,
            Tag::Init,
            &init_payload(rows, cols, &content_caps(&[])),
        );
        ipc::append_frame(&mut link.write, Tag::Resize, &ipc::encode_resize(rows, cols));

        let relay = std::thread::spawn(move || {
            relay_loop(relay_conn, link, (rows, cols), None, None, false, Vec::new(), &mut no_switch)
        });

        // --- synthetic UDP client state ---
        let mut client_term = Terminal::with_scrollback(rows, cols, 0);
        let mut applier = FrameSync::DumpDiff.applier();
        let mut applied_data: Vec<u8> = Vec::new();
        let mut applied_num = 0u64;
        let mut acked_frame = 0u64;
        let mut input_acked = 0u64;
        let mut outbox = InputOutbox::new();
        outbox.push(b"hi\n");
        let mut saw_full = false;
        let mut saw_diff = false;

        // --- synthetic daemon state ---
        let mut dterm = Terminal::with_scrollback(rows, cols, 1000);
        fill_screen(&mut dterm);
        let mut dprod = FrameProducer::new(rows, cols);
        let mut dread = FrameBuffer::new();
        let mut daemon_input: Vec<u8> = Vec::new();
        let mut saw_lossy_init = false;
        let mut sent_full = false;
        let mut sent_diff = false;

        let mut fragmenter = Fragmenter::new();
        let mut assembly = FragmentAssembly::new();

        let mut shutting = false;
        let mut done = false;
        let deadline = now_ms() + 15_000;
        while now_ms() < deadline {
            // client -> relay: the mosh cumulative-retransmit message.
            let flags = if shutting { sync::CLIENT_FLAG_SHUTDOWN } else { 0 };
            let msg = ClientMessage {
                flags,
                caps: caps::own_table(&[]),
                acked_frame,
                rows,
                cols,
                input_base: outbox.base(),
                input: outbox.pending().to_vec(),
            };
            for frag in fragmenter.make_fragments(&msg.encode(), sync::FRAGMENT_CONTENTS_MAX) {
                client_conn.send(&frag.to_bytes()).unwrap();
            }

            std::thread::sleep(Duration::from_millis(20));

            // relay -> client: drain frames and apply them.
            loop {
                match client_conn.recv() {
                    Ok(Some(payload)) => {
                        let Ok(frag) = sync::Fragment::from_bytes(&payload) else {
                            continue;
                        };
                        let Some(assembled) = assembly.add(frag) else {
                            continue;
                        };
                        let Ok(frame) = ServerFrame::decode(&assembled) else {
                            continue;
                        };
                        input_acked = input_acked.max(frame.input_ack);
                        outbox.ack(input_acked);
                        match &frame.body {
                            FrameBody::Full(_) => saw_full = true,
                            FrameBody::Diff { .. } => saw_diff = true,
                            _ => {}
                        }
                        match applier.apply(rows, cols, &applied_data, &mut client_term, &frame.body)
                        {
                            ApplyOutcome::Advanced { dump } => {
                                applied_data = dump;
                                applied_num = frame.frame_num;
                            }
                            ApplyOutcome::AdvancedNoDump => applied_num = frame.frame_num,
                            ApplyOutcome::NoChange | ApplyOutcome::ReackAndWait => {}
                        }
                        acked_frame = acked_frame.max(applied_num);
                    }
                    Ok(None) => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }

            // daemon side: read what the relay forwarded to us.
            let _ = dread.read_from(daemon_end.as_raw_fd());
            while let Ok(Some(frame)) = dread.next() {
                match frame.tag {
                    Tag::Init => {
                        // Confirm the relay Init'd us as a LOSSY frame client.
                        saw_lossy_init |= frame
                            .payload
                            .get(4..)
                            .and_then(|b| caps::decode_table(b).ok())
                            .is_some_and(|(table, _)| caps::find(&table, CAP_LOSSY).is_some());
                    }
                    Tag::Input => daemon_input.extend_from_slice(&frame.payload),
                    Tag::FrameAck => {
                        if let Some((acked, _flags)) = ipc::decode_frame_ack(&frame.payload) {
                            dprod.ack(acked);
                        }
                    }
                    _ => {}
                }
            }

            // daemon: produce the Full only after the relay has forwarded the
            // client's input — proving the UDP remote is pinned, so the relay
            // (no retransmit buffer in 3.1a) will not drop the frame.
            if !sent_full && !daemon_input.is_empty() {
                write_daemon_frame(&daemon_end, &mut dprod, &dterm);
                sent_full = true;
            }
            // After the client acks frame 1 (relay -> Tag::FrameAck -> base 1),
            // a small append now encodes as a Diff anchored at that base.
            if sent_full && !sent_diff && dprod.acked_num() >= 1 {
                dterm.process(b"edit ");
                write_daemon_frame(&daemon_end, &mut dprod, &dterm);
                sent_diff = true;
            }

            let converged =
                Snapshot::from_term(&client_term) == Snapshot::from_term(&dterm);
            if sent_diff
                && applied_num >= 2
                && saw_full
                && saw_diff
                && converged
                && daemon_input == b"hi\n"
            {
                if shutting {
                    done = true;
                    break;
                }
                // First fully-converged pass: request shutdown, then loop once
                // more so the relay sees the flag and winds down.
                shutting = true;
            }
        }

        assert!(
            done,
            "relay did not converge: saw_full={saw_full} saw_diff={saw_diff} \
             applied_num={applied_num} daemon_input={daemon_input:?} \
             converged={}",
            Snapshot::from_term(&client_term) == Snapshot::from_term(&dterm)
        );
        assert!(
            saw_lossy_init,
            "the relay must Init the daemon as a lossy frame client (CAP_LOSSY)"
        );
        assert_eq!(daemon_input, b"hi\n", "typed input must reach the daemon");

        // The CLIENT_FLAG_SHUTDOWN we sent makes the relay forward Tag::Detach and
        // wind down, so the loop returns Ok.
        relay.join().unwrap().unwrap();
    }

    /// The ENVELOPED mirror of `relay_bridges_frames_acks_and_input_over_udp`
    /// (RFC 0011 conformance for the relay lane): the same real `relay_loop`
    /// between a synthetic lossy daemon and a synthetic UDP client, but with
    /// `enveloped: true` and a LIVE agent endpoint. Asserts the frame/ack/
    /// input bridge works behind the §2 envelope, that a forwarded agent
    /// connection round-trips request→reply through the relay on an
    /// `agent`-kind channel (§5), and that no relay frame carries the retired
    /// capability ids 6/7/8 (§7).
    #[test]
    fn enveloped_relay_bridges_frames_input_and_agent_channels() {
        use crate::remote::agent::{AgentChannelMux, AgentClient};
        use std::io::Read as _;
        use std::os::unix::net::UnixListener;
        use std::path::PathBuf;

        let (rows, cols) = (24u16, 80u16);
        const AGENT_REQUEST: &[u8] = b"AGENT-REQUEST-PING";
        const AGENT_REPLY: &[u8] = b"AGENT-REPLY-PONG";

        // A live agent endpoint under a SHORT /tmp base (SUN_LEN); the
        // test-as-consumer dials its well-known agent/sock, exactly what a
        // forwarded `git push` would use as SSH_AUTH_SOCK.
        let pid = std::process::id();
        let base = PathBuf::from(format!("/tmp/posh-envrelay-{pid}"));
        std::fs::remove_dir_all(&base).ok();
        std::os::unix::fs::DirBuilderExt::mode(std::fs::DirBuilder::new().recursive(true), 0o700)
            .create(&base)
            .unwrap();
        let endpoint = AgentEndpoint::new(&base).unwrap();
        let agent_sock = endpoint.sock_path().to_path_buf();
        // The fake LOCAL agent behind the client-side proxy.
        let fake_sock = PathBuf::from(format!("/tmp/posh-envrelay-agt-{pid}.sock"));
        std::fs::remove_file(&fake_sock).ok();
        let fake_listener = UnixListener::bind(&fake_sock).unwrap();
        fake_listener.set_nonblocking(true).unwrap();

        // UDP loopback transport.
        let key = Key::random();
        let (relay_conn, port) = Connection::server((62700, 62799), &key, Family::Inet).unwrap();
        let addr = format!("127.0.0.1:{port}").parse().unwrap();
        let mut client_conn = Connection::client(addr, &key).unwrap();

        let (relay_end, daemon_end) = UnixStream::pair().unwrap();
        relay_end.set_nonblocking(true).unwrap();
        daemon_end.set_nonblocking(true).unwrap();
        let mut link = DaemonLink {
            stream: relay_end,
            read: FrameBuffer::new(),
            write: Vec::new(),
            frame_offset: 0,
        };
        ipc::append_frame(
            &mut link.write,
            Tag::Init,
            &init_payload(rows, cols, &content_caps(&[])),
        );
        ipc::append_frame(&mut link.write, Tag::Resize, &ipc::encode_resize(rows, cols));

        let relay = std::thread::spawn(move || {
            relay_loop(
                relay_conn,
                link,
                (rows, cols),
                Some(endpoint),
                None,
                true,
                Vec::new(),
                &mut no_switch,
            )
        });

        // --- synthetic UDP client state (drive_client's enveloped mirror) ---
        let mut client_term = Terminal::with_scrollback(rows, cols, 0);
        let mut applier = FrameSync::DumpDiff.applier();
        let mut applied_data: Vec<u8> = Vec::new();
        let mut applied_num = 0u64;
        let mut acked_frame = 0u64;
        let mut input_acked = 0u64;
        let mut outbox = InputOutbox::new();
        outbox.push(b"hi\n");
        let mut saw_full = false;
        let mut saw_diff = false;
        let mut seen_cap_ids: Vec<u8> = Vec::new();
        let mut seen_ident: Option<caps::ServerIdent> = None;
        let mut agent_mux = AgentChannelMux::new_client();
        let mut proxy = AgentClient::new(fake_sock.clone());

        // --- synthetic daemon state ---
        let mut dterm = Terminal::with_scrollback(rows, cols, 1000);
        fill_screen(&mut dterm);
        let mut dprod = FrameProducer::new(rows, cols);
        let mut dread = FrameBuffer::new();
        let mut daemon_input: Vec<u8> = Vec::new();
        let mut sent_full = false;
        let mut sent_diff = false;

        let mut fragmenter = Fragmenter::new();
        let mut assembly = FragmentAssembly::new();

        // The agent consumer dials the endpoint's well-known sock (claimed at
        // construction, so connectable as soon as the listener backlog is up)
        // and sends its request; the reply must come back through the whole
        // enveloped path.
        let consumer_deadline = now_ms() + 5_000;
        let mut consumer = loop {
            match UnixStream::connect(&agent_sock) {
                Ok(s) => break s,
                Err(e) => assert!(
                    now_ms() < consumer_deadline,
                    "agent/sock never became connectable: {e} \
                     (path {agent_sock:?}, symlink exists: {}, target: {:?}, \
                     relay thread finished: {}, dir: {:?})",
                    agent_sock.symlink_metadata().is_ok(),
                    std::fs::read_link(&agent_sock),
                    relay.is_finished(),
                    std::fs::read_dir(base.join("agent")).map(|d| d
                        .filter_map(|e| e.ok().map(|e| e.file_name()))
                        .collect::<Vec<_>>()),
                ),
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        consumer.write_all(AGENT_REQUEST).unwrap();
        consumer.set_nonblocking(true).unwrap();
        let mut fake_agent_side: Option<UnixStream> = None;
        let mut fake_request: Vec<u8> = Vec::new();
        let mut fake_replied = false;
        let mut agent_reply: Vec<u8> = Vec::new();

        let mut shutting = false;
        let mut done = false;
        let deadline = now_ms() + 15_000;
        while now_ms() < deadline {
            // client -> relay: the session message, sealed on its channel.
            // RFC 0013: request the relay's identity + on-demand state via
            // the released ids; the assertions below pin they are answered.
            let flags = if shutting { sync::CLIENT_FLAG_SHUTDOWN } else { 0 };
            let msg = ClientMessage {
                flags,
                caps: caps::own_table(&[
                    Cap {
                        id: caps::CAP_SERVER_IDENT,
                        payload: vec![],
                    },
                    Cap {
                        id: caps::CAP_SERVER_STATE,
                        payload: vec![],
                    },
                ]),
                acked_frame,
                rows,
                cols,
                input_base: outbox.base(),
                input: outbox.pending().to_vec(),
            };
            let encoded = msg.encode();
            let wire = channel::seal_instruction(true, &encoded);
            for frag in fragmenter.make_fragments(&wire, sync::FRAGMENT_CONTENTS_MAX) {
                client_conn.send(&frag.to_bytes()).unwrap();
            }
            // The client half of the agent path (mirrors drive_client):
            // local-agent reads onto the mux, then drain its due instructions.
            agent_mux.queue_records(&proxy.read_channels());
            for (chan, payload) in agent_mux.outgoing(now_ms(), 50) {
                let awire = channel::seal_on(true, chan, &payload);
                for frag in fragmenter.make_fragments(&awire, sync::FRAGMENT_CONTENTS_MAX) {
                    client_conn.send(&frag.to_bytes()).unwrap();
                }
            }

            std::thread::sleep(Duration::from_millis(20));

            // relay -> client: dispatch instructions by channel kind.
            loop {
                match client_conn.recv() {
                    Ok(Some(payload)) => {
                        let Ok(frag) = sync::Fragment::from_bytes(&payload) else {
                            continue;
                        };
                        let Some(assembled) = assembly.add(frag) else {
                            continue;
                        };
                        let Some((chan, message)) =
                            channel::open_any_instruction(true, &assembled)
                        else {
                            continue;
                        };
                        if chan.kind() == channel::KIND_AGENT {
                            let recs = agent_mux.on_instruction(chan, message);
                            let replies = proxy.apply_records(&recs);
                            agent_mux.queue_records(&replies);
                            continue;
                        }
                        let Ok(frame) = ServerFrame::decode(message) else {
                            continue;
                        };
                        for cap in &frame.caps {
                            if !seen_cap_ids.contains(&cap.id) {
                                seen_cap_ids.push(cap.id);
                            }
                            if cap.id == caps::CAP_SERVER_IDENT {
                                seen_ident = caps::decode_server_ident(&cap.payload).ok();
                            }
                        }
                        input_acked = input_acked.max(frame.input_ack);
                        outbox.ack(input_acked);
                        match &frame.body {
                            FrameBody::Full(_) => saw_full = true,
                            FrameBody::Diff { .. } => saw_diff = true,
                            _ => {}
                        }
                        match applier.apply(
                            rows,
                            cols,
                            &applied_data,
                            &mut client_term,
                            &frame.body,
                        ) {
                            ApplyOutcome::Advanced { dump } => {
                                applied_data = dump;
                                applied_num = frame.frame_num;
                            }
                            ApplyOutcome::AdvancedNoDump => applied_num = frame.frame_num,
                            ApplyOutcome::NoChange | ApplyOutcome::ReackAndWait => {}
                        }
                        acked_frame = acked_frame.max(applied_num);
                    }
                    Ok(None) => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }

            // The fake local agent: accept the proxy's dial, then answer the
            // forwarded request with the canned reply.
            if fake_agent_side.is_none() {
                if let Ok((s, _)) = fake_listener.accept() {
                    s.set_nonblocking(true).unwrap();
                    fake_agent_side = Some(s);
                }
            }
            if let Some(s) = fake_agent_side.as_mut() {
                let mut buf = [0u8; 256];
                if let Ok(n) = s.read(&mut buf) {
                    fake_request.extend_from_slice(&buf[..n]);
                }
                if !fake_replied && fake_request == AGENT_REQUEST {
                    s.write_all(AGENT_REPLY).unwrap();
                    fake_replied = true;
                }
            }
            // The consumer end: collect the reply relayed back through the
            // endpoint's socket.
            {
                let mut buf = [0u8; 256];
                if let Ok(n) = consumer.read(&mut buf) {
                    agent_reply.extend_from_slice(&buf[..n]);
                }
            }

            // daemon side: read what the relay forwarded to us.
            let _ = dread.read_from(daemon_end.as_raw_fd());
            while let Ok(Some(frame)) = dread.next() {
                match frame.tag {
                    Tag::Input => daemon_input.extend_from_slice(&frame.payload),
                    Tag::FrameAck => {
                        if let Some((acked, _flags)) = ipc::decode_frame_ack(&frame.payload) {
                            dprod.ack(acked);
                        }
                    }
                    _ => {}
                }
            }
            if !sent_full && !daemon_input.is_empty() {
                write_daemon_frame(&daemon_end, &mut dprod, &dterm);
                sent_full = true;
            }
            if sent_full && !sent_diff && dprod.acked_num() >= 1 {
                dterm.process(b"edit ");
                write_daemon_frame(&daemon_end, &mut dprod, &dterm);
                sent_diff = true;
            }

            let converged = Snapshot::from_term(&client_term) == Snapshot::from_term(&dterm);
            if sent_diff
                && applied_num >= 2
                && saw_full
                && saw_diff
                && converged
                && daemon_input == b"hi\n"
                && agent_reply == AGENT_REPLY
            {
                if shutting {
                    done = true;
                    break;
                }
                // Fully converged: request shutdown, then loop once more so
                // the relay sees the flag and winds down.
                shutting = true;
            }
        }

        assert!(
            done,
            "enveloped relay did not converge: saw_full={saw_full} saw_diff={saw_diff} \
             applied_num={applied_num} daemon_input={daemon_input:?} \
             agent_reply={agent_reply:?} converged={}",
            Snapshot::from_term(&client_term) == Snapshot::from_term(&dterm)
        );
        assert_eq!(daemon_input, b"hi\n", "typed input must reach the daemon");
        assert_eq!(
            agent_reply, AGENT_REPLY,
            "the agent reply must round-trip through the relay's agent channel"
        );
        for id in [CAP_AGENT_FORWARD, CAP_AGENT_DATA, CAP_AGENT_ACK] {
            assert!(
                !seen_cap_ids.contains(&id),
                "retired cap id {id} rode an enveloped relay frame (RFC 0011 §7); \
                 saw {seen_cap_ids:?}"
            );
        }
        // RFC 0013: the relay answered both introspection requests — the
        // identity entry decodes to this build, and state came under the
        // RELEASED id (14), never legacy 224 (nobody requested it).
        let ident = seen_ident.expect("the relay never delivered CAP_SERVER_IDENT");
        assert_eq!(ident.version, env!("POSH_VERSION"));
        assert_eq!(ident.git_sha, env!("POSH_GIT_SHA"));
        assert!(
            seen_cap_ids.contains(&caps::CAP_SERVER_STATE),
            "no CAP_SERVER_STATE on any relay frame; saw {seen_cap_ids:?}"
        );
        assert!(
            !seen_cap_ids.contains(&caps::CAP_DIAG),
            "state must ride the requested id, not legacy 224; saw {seen_cap_ids:?}"
        );

        relay.join().unwrap().unwrap();
        std::fs::remove_dir_all(&base).ok();
        std::fs::remove_file(&fake_sock).ok();
    }

    // ---- 3.1b reliability: loss / roam / resync / heartbeat ----------------

    /// A loopback rig for the reliability tests: a real `relay_loop` thread
    /// between a synthetic lossy DAEMON (a real `FrameProducer` over a
    /// `UnixStream` pair — no self-ack) and a synthetic UDP CLIENT (a `Terminal` +
    /// `FrameApplier` + `InputOutbox` over a `Connection` loopback). Loss is
    /// injected on the CLIENT's receive side (`drop_incoming`): indistinguishable
    /// from wire loss to the relay, since the client never acks the dropped frame,
    /// so the relay's held frame survives and its RTO retransmit redelivers it.
    /// One-shot `pending_flags` drive a roam (silence) or a RESYNC.
    struct Harness {
        client_conn: Connection,
        fragmenter: Fragmenter,
        assembly: FragmentAssembly,
        rows: u16,
        cols: u16,
        // client model
        client_term: Terminal,
        applier: Box<dyn FrameApplier>,
        applied_data: Vec<u8>,
        applied_num: u64,
        acked_frame: u64,
        input_acked: u64,
        /// The highest echo ack any frame carried (the matured one).
        echo_acked: u64,
        /// Whether some frame ever carried an echo ack BELOW its input ack —
        /// the maturity gap the echo-ack tracker exists to create.
        saw_echo_lag: bool,
        outbox: InputOutbox,
        // client knobs
        drop_incoming: usize,
        pending_flags: u8,
        saw_full: bool,
        saw_diff: bool,
        // daemon model
        daemon_end: UnixStream,
        dterm: Terminal,
        dprod: FrameProducer,
        dread: FrameBuffer,
        daemon_input: Vec<u8>,
        saw_lossy_init: bool,
        saw_resync_ack: bool,
        /// Every FDR 0012 switch the relay asked the connector for:
        /// `(group, session, the daemon end of the socketpair handed back)`.
        switch_daemons: std::sync::Arc<std::sync::Mutex<Vec<(String, String, UnixStream)>>>,
        // the relay thread
        relay: Option<std::thread::JoinHandle<Result<()>>>,
    }

    impl Harness {
        fn new() -> Harness {
            let (rows, cols) = (24u16, 80u16);
            let key = Key::random();
            let (relay_conn, port) =
                Connection::server((62700, 62799), &key, Family::Inet).unwrap();
            let addr = format!("127.0.0.1:{port}").parse().unwrap();
            let client_conn = Connection::client(addr, &key).unwrap();

            let (relay_end, daemon_end) = UnixStream::pair().unwrap();
            relay_end.set_nonblocking(true).unwrap();
            daemon_end.set_nonblocking(true).unwrap();

            let mut link = DaemonLink {
                stream: relay_end,
                read: FrameBuffer::new(),
                write: Vec::new(),
                frame_offset: 0,
            };
            // The relay would send Init+Resize after connect_or_create; queue them
            // so the daemon side can confirm the lossy Init.
            ipc::append_frame(
                &mut link.write,
                Tag::Init,
                &init_payload(rows, cols, &content_caps(&[])),
            );
            ipc::append_frame(&mut link.write, Tag::Resize, &ipc::encode_resize(rows, cols));

            let switch_daemons: std::sync::Arc<
                std::sync::Mutex<Vec<(String, String, UnixStream)>>,
            > = Default::default();
            let recorded = switch_daemons.clone();
            let relay = std::thread::spawn(move || {
                // The switch connector seam: hand the relay one end of a fresh
                // socketpair and keep the other as the target "daemon".
                let mut connect = move |group: &str, session: &str| {
                    let (relay_side, daemon_side) = UnixStream::pair().unwrap();
                    daemon_side.set_nonblocking(true).unwrap();
                    recorded.lock().unwrap().push((group.into(), session.into(), daemon_side));
                    Ok(relay_side)
                };
                relay_loop(
                    relay_conn,
                    link,
                    (rows, cols),
                    None,
                    None,
                    false,
                    content_caps(&[]),
                    &mut connect,
                )
            });

            let mut dterm = Terminal::with_scrollback(rows, cols, 1000);
            fill_screen(&mut dterm);

            Harness {
                client_conn,
                fragmenter: Fragmenter::new(),
                assembly: FragmentAssembly::new(),
                rows,
                cols,
                client_term: Terminal::with_scrollback(rows, cols, 0),
                applier: FrameSync::DumpDiff.applier(),
                applied_data: Vec::new(),
                applied_num: 0,
                acked_frame: 0,
                input_acked: 0,
                echo_acked: 0,
                saw_echo_lag: false,
                outbox: InputOutbox::new(),
                drop_incoming: 0,
                pending_flags: 0,
                saw_full: false,
                saw_diff: false,
                daemon_end,
                dterm,
                dprod: FrameProducer::new(rows, cols),
                dread: FrameBuffer::new(),
                daemon_input: Vec::new(),
                saw_lossy_init: false,
                saw_resync_ack: false,
                switch_daemons,
                relay: Some(relay),
            }
        }

        /// Point the harness's daemon model at a NEW daemon end (the target
        /// of an FDR 0012 switch): a fresh screen, a fresh producer numbering
        /// from 1, an empty read buffer, and the Init/input observations
        /// cleared. The CLIENT model is untouched — exactly the viewport's
        /// situation across a switch.
        fn retarget_daemon(&mut self, daemon_end: UnixStream) {
            self.daemon_end = daemon_end;
            self.dterm = Terminal::with_scrollback(self.rows, self.cols, 1000);
            self.dterm.process(b"\x1b[2J\x1b[Hswitched-target-screen\r\n");
            self.dprod = FrameProducer::new(self.rows, self.cols);
            self.dread = FrameBuffer::new();
            self.daemon_input.clear();
            self.saw_lossy_init = false;
        }

        /// Deliver a daemon-side `Tag::Switch` (the session daemon routing an
        /// in-session `posh attach <sibling>` to this viewport's relay).
        fn daemon_switch(&self, group: &str, session: &str) {
            let mut rec = Vec::new();
            ipc::append_frame(&mut rec, Tag::Switch, &ipc::encode_switch_target(group, session));
            util::write_all_retry(self.daemon_end.as_raw_fd(), &rec, 1000).unwrap();
        }

        /// The daemon end handed out for the `n`th switch, once the relay has
        /// asked for it (bounded wait).
        fn take_switch_daemon(&self, n: usize) -> (String, String, UnixStream) {
            let deadline = now_ms() + 3000;
            loop {
                {
                    let mut g = self.switch_daemons.lock().unwrap();
                    if g.len() > n {
                        return g.remove(n);
                    }
                }
                assert!(now_ms() < deadline, "the relay never asked the switch connector");
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        /// Build and send one cumulative-retransmit `ClientMessage` from the
        /// current client state, folding in and clearing any one-shot flags (as
        /// the real client clears RESYNC/SHUTDOWN after one send).
        fn client_tick(&mut self) {
            let msg = ClientMessage {
                flags: self.pending_flags,
                caps: caps::own_table(&[]),
                acked_frame: self.acked_frame,
                rows: self.rows,
                cols: self.cols,
                input_base: self.outbox.base(),
                input: self.outbox.pending().to_vec(),
            };
            self.pending_flags = 0;
            for frag in self
                .fragmenter
                .make_fragments(&msg.encode(), sync::FRAGMENT_CONTENTS_MAX)
            {
                self.client_conn.send(&frag.to_bytes()).unwrap();
            }
        }

        /// Drain frames the relay sent and apply them — unless dropped (loss
        /// injection on the relay->client path). Updates apply/ack bookkeeping and
        /// the Full/Diff-seen flags. The `input_ack` is read from EVERY frame
        /// (even an Empty heartbeat) before the body is applied.
        fn client_recv(&mut self) {
            loop {
                match self.client_conn.recv() {
                    Ok(Some(payload)) => {
                        let Ok(frag) = sync::Fragment::from_bytes(&payload) else {
                            continue;
                        };
                        let Some(assembled) = self.assembly.add(frag) else {
                            continue;
                        };
                        let Ok(frame) = ServerFrame::decode(&assembled) else {
                            continue;
                        };
                        if self.drop_incoming > 0 {
                            self.drop_incoming -= 1;
                            continue; // simulate wire loss on the relay->client path
                        }
                        self.input_acked = self.input_acked.max(frame.input_ack);
                        self.echo_acked = self.echo_acked.max(frame.echo_ack);
                        if frame.echo_ack < frame.input_ack {
                            self.saw_echo_lag = true;
                        }
                        self.outbox.ack(self.input_acked);
                        match &frame.body {
                            FrameBody::Full(_) => self.saw_full = true,
                            FrameBody::Diff { .. } => self.saw_diff = true,
                            _ => {}
                        }
                        match self.applier.apply(
                            self.rows,
                            self.cols,
                            &self.applied_data,
                            &mut self.client_term,
                            &frame.body,
                        ) {
                            ApplyOutcome::Advanced { dump } => {
                                self.applied_data = dump;
                                self.applied_num = frame.frame_num;
                            }
                            ApplyOutcome::AdvancedNoDump => self.applied_num = frame.frame_num,
                            ApplyOutcome::NoChange | ApplyOutcome::ReackAndWait => {}
                        }
                        self.acked_frame = self.acked_frame.max(self.applied_num);
                    }
                    Ok(None) => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
        }

        /// Read whatever the relay forwarded to the daemon: confirm the lossy
        /// Init, collect input, and apply frame-acks exactly as the real daemon's
        /// `apply_frame_ack` does (advance the base; RESYNC drops it).
        fn daemon_pump(&mut self) {
            let _ = self.dread.read_from(self.daemon_end.as_raw_fd());
            while let Ok(Some(rec)) = self.dread.next() {
                match rec.tag {
                    Tag::Init => {
                        self.saw_lossy_init |= rec
                            .payload
                            .get(4..)
                            .and_then(|b| caps::decode_table(b).ok())
                            .is_some_and(|(t, _)| caps::find(&t, CAP_LOSSY).is_some());
                    }
                    Tag::Input => self.daemon_input.extend_from_slice(&rec.payload),
                    Tag::FrameAck => {
                        if let Some((acked, flags)) = ipc::decode_frame_ack(&rec.payload) {
                            self.dprod.ack(acked);
                            if flags & ipc::FRAME_ACK_RESYNC != 0 {
                                self.dprod.drop_acked_base();
                                self.saw_resync_ack = true;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        /// Produce one lossy visible frame from the current daemon screen (no
        /// self-ack — the base advances only on a forwarded FrameAck).
        fn daemon_produce(&mut self) {
            write_daemon_frame(&self.daemon_end, &mut self.dprod, &self.dterm);
        }

        fn converged(&self) -> bool {
            Snapshot::from_term(&self.client_term) == Snapshot::from_term(&self.dterm)
        }

        /// One driver step: client sends, brief settle, then both directions pump.
        fn step(&mut self) {
            self.client_tick();
            std::thread::sleep(Duration::from_millis(20));
            self.client_recv();
            self.daemon_pump();
        }

        /// Wind the relay down (CLIENT_FLAG_SHUTDOWN -> Tag::Detach) and join,
        /// pumping the daemon side so it drains and the socket never wedges.
        fn join(mut self) {
            self.pending_flags |= sync::CLIENT_FLAG_SHUTDOWN;
            self.client_tick();
            let Some(handle) = self.relay.take() else {
                return;
            };
            let deadline = now_ms() + 3000;
            while now_ms() < deadline && !handle.is_finished() {
                self.daemon_pump();
                std::thread::sleep(Duration::from_millis(10));
            }
            handle.join().unwrap().unwrap();
        }
    }

    /// FDR 0012 §3.1 end-to-end on the per-invocation relay (posh#185):
    /// converge on A with input acked, deliver a daemon `Tag::Switch` to B,
    /// and assert the relay re-homes through the connector seam (B is Init'd
    /// lossy), B's frames land ABOVE A's ceiling so the client converges on
    /// B's screen, post-switch input at the client's continuing outbox offset
    /// reaches B (posh#186), and the relay thread is still running afterward.
    /// The client's A-numbered acks during the hand-over must not trip the
    /// leg's offset translation (a debug build panics on underflow).
    #[test]
    fn relay_switch_rehomes_with_frame_and_input_continuity() {
        let mut h = Harness::new();
        // Converge on A with some input delivered, so the client's outbox
        // (and the relay's inbox) sit past offset 0 before the switch.
        h.outbox.push(b"pre");
        h.daemon_produce();
        for _ in 0..50 {
            h.step();
            if h.converged() && h.input_acked == 3 {
                break;
            }
        }
        assert!(h.converged(), "converged on A first");
        assert_eq!(h.input_acked, 3, "pre-switch input acked");
        assert_eq!(h.daemon_input, b"pre");
        let ceiling = h.applied_num;
        assert!(ceiling >= 1);

        // The session daemon routes a switch to this viewport.
        h.daemon_switch("default", "b");
        let (group, session, b_end) = h.take_switch_daemon(0);
        assert_eq!((group.as_str(), session.as_str()), ("default", "b"));
        h.retarget_daemon(b_end);

        // B sees the lossy Init (the retained caps), then produces frame 1.
        for _ in 0..50 {
            h.step();
            if h.saw_lossy_init {
                break;
            }
        }
        assert!(h.saw_lossy_init, "B must be Init'd as a lossy frame client");
        h.daemon_produce();
        for _ in 0..50 {
            h.step();
            if h.converged() {
                break;
            }
        }
        assert!(h.converged(), "the client converges on B's screen");
        assert!(
            h.applied_num > ceiling,
            "B's frame is numbered above A's ceiling: {} > {ceiling}",
            h.applied_num
        );

        // Post-switch input at the CONTINUING outbox offset reaches B.
        h.outbox.push(b"post");
        for _ in 0..50 {
            h.step();
            if h.daemon_input == b"post" {
                break;
            }
        }
        assert_eq!(h.daemon_input, b"post", "post-switch input reaches the NEW daemon (posh#186)");
        assert!(
            !h.relay.as_ref().unwrap().is_finished(),
            "the relay must still be running after the switch"
        );
        h.join();
    }

    /// Drop the daemon's Full off the wire; the relay's held frame is never acked,
    /// so its RTO retransmit redelivers it and the client converges. The single
    /// exercise of the O(1) buffer's recovery path end-to-end.
    #[test]
    fn retransmit_recovers_dropped_frames() {
        let mut h = Harness::new();
        h.outbox.push(b"hi\n");
        // Drop the first two deliveries (the initial send + one retransmit); the
        // second retransmit must get through.
        h.drop_incoming = 2;
        let mut produced = false;

        let deadline = now_ms() + 15_000;
        while now_ms() < deadline {
            h.step();
            // Produce the daemon Full once, after the relay forwarded our input
            // (peer pinned). It will be dropped twice, then retransmitted.
            if !produced && !h.daemon_input.is_empty() {
                h.daemon_produce();
                produced = true;
            }
            if produced && h.saw_full && h.converged() && h.daemon_input == b"hi\n" {
                break;
            }
        }
        assert!(produced, "daemon never saw the forwarded input");
        assert!(h.saw_full, "client never received the Full (retransmit failed)");
        assert!(h.converged(), "client did not converge after drop + retransmit");
        h.join();
    }

    /// Roam: the client goes silent (drops every frame) while the daemon changes
    /// the screen several times, then returns. Each new daemon frame supersedes
    /// the held one — the relay holds only the latest — so on return the client
    /// jumps straight from the base (frame 1) to the final screen (frame 4) via a
    /// single retransmitted, base-anchored Diff. Convergence + that A->final jump
    /// is the end-to-end O(1) proof (the deterministic bound is
    /// `held_frame_is_o1_supersede_drop_clear`).
    #[test]
    fn roam_holds_only_latest_and_reconverges() {
        let mut h = Harness::new();
        h.outbox.push(b"go\n");
        let mut base_sent = false;
        let mut roamed = false;
        let mut extra = 0u32;
        let mut resumed = false;

        let deadline = now_ms() + 20_000;
        while now_ms() < deadline {
            h.step();

            // 1. Establish a base A (frame 1) the client acks.
            if !base_sent && !h.daemon_input.is_empty() {
                h.daemon_produce();
                base_sent = true;
            }
            // 2. Once the client holds A, roam: silence the client (drop all) and
            //    change the daemon screen 3 times. Each frame anchors at the acked
            //    base A (no acks flow) and supersedes the held one.
            if base_sent && !roamed && h.applied_num >= 1 {
                h.drop_incoming = usize::MAX;
                roamed = true;
            }
            if roamed && !resumed && extra < 3 {
                h.dterm.process(format!("roam edit {extra} ").as_bytes());
                h.daemon_produce();
                extra += 1;
            }
            // 3. The client returns: stop dropping. The relay retransmits the one
            //    held (latest, base-A anchored) frame and the client converges.
            if roamed && !resumed && extra == 3 {
                h.drop_incoming = 0;
                resumed = true;
            }
            if resumed && h.converged() && h.applied_num >= 4 {
                break;
            }
        }
        assert!(resumed, "test never reached the roam-return phase");
        assert!(h.converged(), "client did not reconverge after roam");
        assert_eq!(
            h.applied_num, 4,
            "client jumped base(1) -> final(4): the relay held only the latest frame (O(1))"
        );
        h.join();
    }

    /// A client base-sum divergence (`CLIENT_FLAG_RESYNC`) is forwarded as a
    /// `Tag::FrameAck{RESYNC}`; the daemon drops its base so its next frame is a
    /// `Full` that recovers the diverged client.
    #[test]
    fn resync_forces_a_recovering_full() {
        let mut h = Harness::new();
        h.outbox.push(b"x\n");
        let mut base_sent = false;
        let mut diverged = false;
        let mut recovery_sent = false;

        let deadline = now_ms() + 15_000;
        while now_ms() < deadline {
            h.step();

            // 1. Sync the client to a base screen A.
            if !base_sent && !h.daemon_input.is_empty() {
                h.daemon_produce();
                base_sent = true;
            }
            // 2. Diverge: change the daemon screen (A is now stale) and have the
            //    client request a resync. Watch for the RECOVERY Full specifically.
            if base_sent && !diverged && h.applied_num >= 1 {
                h.dterm.process(b"\x1b[2J\x1b[Hdiverged and resynced\r\n");
                h.saw_full = false;
                h.pending_flags |= sync::CLIENT_FLAG_RESYNC;
                diverged = true;
            }
            // 3. After the relay forwards the RESYNC ack (daemon drops its base),
            //    the daemon's next frame is a Full — send it once.
            if h.saw_resync_ack && !recovery_sent {
                h.daemon_produce();
                recovery_sent = true;
            }
            if diverged && h.saw_resync_ack && h.saw_full && h.converged() {
                break;
            }
        }
        assert!(
            h.saw_resync_ack,
            "relay never forwarded a FRAME_ACK_RESYNC to the daemon"
        );
        assert!(h.saw_full, "daemon's post-resync frame was not a recovering Full");
        assert!(h.converged(), "client did not recover after RESYNC");
        h.join();
    }

    /// A static screen still advances the client's `input_ack`: input typed after
    /// the last visible frame is carried forward only by the periodic Empty
    /// heartbeat (no new frame, no force-ack in scope).
    #[test]
    fn heartbeat_advances_input_ack_on_static_screen() {
        let mut h = Harness::new();
        h.outbox.push(b"a\n");
        let first_len = 2u64; // "a\n"
        let total_len = first_len + 5; // + "more\n"
        let mut base_sent = false;
        let mut typed_more = false;

        let deadline = now_ms() + 20_000;
        while now_ms() < deadline {
            h.step();

            // 1. One visible frame carries the first input's ack.
            if !base_sent && !h.daemon_input.is_empty() {
                h.daemon_produce();
                base_sent = true;
            }
            // 2. After the client synced + heard that ack, type MORE input but
            //    keep the screen static (no new daemon frame). Only a heartbeat
            //    Empty frame can now carry the elevated input_ack forward.
            if base_sent && !typed_more && h.applied_num >= 1 && h.input_acked >= first_len {
                h.outbox.push(b"more\n");
                typed_more = true;
            }
            if typed_more && h.input_acked >= total_len && h.outbox.pending().is_empty() {
                break;
            }
        }
        assert!(typed_more, "never reached the static-input phase");
        assert_eq!(
            h.input_acked, total_len,
            "the heartbeat carried the full input ack (\"a\\nmore\\n\")"
        );
        assert!(
            h.outbox.pending().is_empty(),
            "client outbox cleared by the heartbeat ack"
        );
        h.join();
    }

    /// The echo ack MATURES (mosh ECHO_TIMEOUT) instead of mirroring the input
    /// ack: input the relay has just handed to the daemon is acked as received
    /// at once, but as echoed only after the grace period — so the first ack
    /// of fresh input carries `echo_ack < input_ack`, and the matured ack then
    /// rides an Empty even on a static screen. Pre-fix both were equal, which
    /// retired optimistic-echo predictions before the frame carried the echo
    /// (the cursor snapped back to its pre-echo spot: the slow-link offset).
    #[test]
    fn echo_ack_matures_after_the_grace_period_not_on_receipt() {
        let mut h = Harness::new();
        // Observing the lag needs a frame forwarded inside the sub-50 ms
        // grace window — a race against scheduler jitter for any single
        // attempt — so each round types one more byte (opening a fresh
        // window) and produces a frame the moment the relay forwards it,
        // until one such frame is caught carrying the un-matured ack.
        let mut typed_len = 0u64;
        let deadline = now_ms() + 20_000;
        while now_ms() < deadline {
            if !h.saw_echo_lag && h.daemon_input.len() as u64 >= typed_len {
                h.outbox.push(b"x");
                typed_len += 1;
                h.step();
                if h.daemon_input.len() as u64 >= typed_len {
                    // The shell "echoes" the moment the relay hands the
                    // input over: this frame is the fresh-window probe.
                    h.daemon_produce();
                }
                continue;
            }
            h.step();
            // Static screen once the lag was seen: only empties carry acks
            // forward. Done when the matured echo ack has caught up.
            if h.saw_echo_lag && h.echo_acked >= typed_len {
                break;
            }
        }
        assert!(typed_len > 0, "never typed");
        assert_eq!(h.input_acked, typed_len, "the input was acked as received");
        assert_eq!(h.echo_acked, typed_len, "…and, later, as echoed");
        assert!(
            h.saw_echo_lag,
            "the echo frame must have carried echo_ack < input_ack: the echo ack \
             matures after ECHO_TIMEOUT instead of mirroring the input ack"
        );
        h.join();
    }

    // ---- 3.2 capability bridging: agent-terminate, content-forward ---------

    /// The outgoing agent-cap stamping (Task 3.2): no endpoint ⇒ nothing;
    /// endpoint-but-peer-unseen ⇒ advertise CAP_AGENT_FORWARD only (RFC 0001: no
    /// DATA/ACK before the peer's own AGENT_FORWARD); peer seen ⇒ FORWARD plus the
    /// pending DATA + ACK. The mirror of `content_caps`'s daemon-facing split.
    /// RFC 0011 §7: the relay MUST NOT stamp the retired agent capability
    /// ids onto enveloped frames — agent traffic rides its own `agent`-kind
    /// channels there. The same state on a baseline connection emits all
    /// three (the test below).
    #[test]
    fn agent_caps_are_retired_on_enveloped_connections() {
        let mut stream = AgentStream::new();
        stream.send(&AgentRecord {
            channel: 1,
            kind: RecordKind::Data,
            payload: b"pending agent bytes".to_vec(),
        });
        assert!(
            agent_caps(&mut stream, true, true, true).is_empty(),
            "ids 6/7/8 are retired on enveloped connections (RFC 0011 §7)"
        );
    }

    #[test]
    fn agent_caps_advertises_forward_and_gates_data_on_seen() {
        let mut stream = AgentStream::new();
        stream.send(&AgentRecord {
            channel: 1,
            kind: RecordKind::Data,
            payload: b"x".to_vec(),
        });

        // No endpoint: no agent caps at all, even if the peer was seen.
        assert!(agent_caps(&mut stream, true, false, false).is_empty());

        // Endpoint up, peer not yet seen: advertise FORWARD, withhold DATA/ACK.
        let before = agent_caps(&mut stream, false, true, false);
        assert!(caps::find(&before, CAP_AGENT_FORWARD).is_some());
        assert!(
            caps::find(&before, CAP_AGENT_DATA).is_none(),
            "no DATA before the peer's AGENT_FORWARD"
        );
        assert!(caps::find(&before, CAP_AGENT_ACK).is_none());

        // Peer seen: FORWARD + the pending DATA + the ACK.
        let after = agent_caps(&mut stream, true, true, false);
        assert!(caps::find(&after, CAP_AGENT_FORWARD).is_some());
        assert!(
            caps::find(&after, CAP_AGENT_DATA).is_some(),
            "pending agent bytes ride as DATA once the peer is seen"
        );
        assert!(caps::find(&after, CAP_AGENT_ACK).is_some());
    }

    /// Task 3.2 acceptance: agent forwarding TERMINATES at the relay and
    /// round-trips through it, and the relay-terminated agent caps NEVER reach the
    /// daemon. Rig: a real `relay_loop` with a live `AgentEndpoint`; a synthetic
    /// UDP CLIENT that advertises CAP_AGENT_FORWARD and decodes/replies to agent
    /// records directly (a lightweight stand-in for the `AgentClient` proxy); and
    /// a fake agent CONSUMER (a plain unix socket — the `git`/`ssh` end) dialing
    /// the endpoint's `agent/sock`. The consumer's request rides Open+Data records
    /// out as CAP_AGENT_DATA on the relay's frames; the client's reply rides
    /// CAP_AGENT_DATA back and the relay writes it to the consumer socket. The
    /// synthetic DAEMON (a `UnixStream` pair) is inspected to prove its Init caps
    /// carry NO CAP_AGENT_* even though the client advertised them.
    #[test]
    fn agent_forwarding_terminates_at_relay_and_round_trips() {
        use crate::remote::agent::AgentEndpoint;
        use std::io::{Read, Write};
        use std::os::unix::fs::DirBuilderExt;
        use std::sync::atomic::{AtomicU32, Ordering};

        let (rows, cols) = (24u16, 80u16);

        // Relay AgentEndpoint under a SHORT /tmp base (SUN_LEN, like agent.rs).
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = unsafe { libc::getpid() };
        let base = std::path::PathBuf::from(format!("/tmp/posh-relay-agt-{pid}-{n}"));
        std::fs::remove_dir_all(&base).ok();
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&base)
            .unwrap();
        let endpoint = AgentEndpoint::new(&base).unwrap();
        let agent_sock = endpoint.sock_path().to_path_buf();

        // UDP loopback + daemon socket pair.
        let key = Key::random();
        let (relay_conn, port) = Connection::server((62700, 62799), &key, Family::Inet).unwrap();
        let addr = format!("127.0.0.1:{port}").parse().unwrap();
        let mut client_conn = Connection::client(addr, &key).unwrap();

        let (relay_end, daemon_end) = UnixStream::pair().unwrap();
        relay_end.set_nonblocking(true).unwrap();
        daemon_end.set_nonblocking(true).unwrap();

        // The Init the relay would send: the CLIENT advertises CAP_AGENT_FORWARD,
        // but `content_caps` strips it so the daemon Init carries only content caps.
        let client_advertised = vec![
            Cap {
                id: CAP_AGENT_FORWARD,
                payload: vec![],
            },
            Cap {
                id: CAP_SCROLLBACK,
                payload: vec![0],
            },
        ];
        let mut link = DaemonLink {
            stream: relay_end,
            read: FrameBuffer::new(),
            write: Vec::new(),
            frame_offset: 0,
        };
        ipc::append_frame(
            &mut link.write,
            Tag::Init,
            &init_payload(rows, cols, &content_caps(&client_advertised)),
        );
        ipc::append_frame(&mut link.write, Tag::Resize, &ipc::encode_resize(rows, cols));

        let relay = std::thread::spawn(move || {
            relay_loop(
                relay_conn,
                link,
                (rows, cols),
                Some(endpoint),
                None,
                false,
                Vec::new(),
                &mut no_switch,
            )
        });

        // The agent CONSUMER dials the relay's agent/sock and issues one request.
        // The listener socket exists (bound in AgentEndpoint::new before the thread
        // spawn), so this connect + write queue for the relay's first poll.
        let mut consumer = UnixStream::connect(&agent_sock).unwrap();
        consumer.set_nonblocking(true).unwrap();
        consumer.write_all(b"REQUEST").unwrap();

        // Synthetic UDP client: decode agent records, reply to the request.
        let mut cstream = AgentStream::new();
        let mut client_agent_seen = false;
        let mut saw_open = false;
        let mut got_request = false;
        let mut sent_reply = false;

        let mut fragmenter = Fragmenter::new();
        let mut assembly = FragmentAssembly::new();

        // Daemon side: capture the Init caps once (must carry no agent caps).
        let mut dread = FrameBuffer::new();
        let mut daemon_init_caps: Option<Vec<Cap>> = None;

        let mut consumer_reply: Vec<u8> = Vec::new();
        let mut done = false;
        let deadline = now_ms() + 15_000;
        while now_ms() < deadline {
            // client -> relay: advertise FORWARD; add DATA/ACK once FORWARD is seen.
            let mut extras = vec![Cap {
                id: CAP_AGENT_FORWARD,
                payload: vec![],
            }];
            if client_agent_seen {
                extras.extend(caps::encode_agent_data(cstream.send_base(), cstream.pending()));
                extras.push(caps::encode_agent_ack(cstream.recv_ack()));
            }
            let msg = ClientMessage {
                flags: 0,
                caps: caps::own_table(&extras),
                acked_frame: 0,
                rows,
                cols,
                input_base: 0,
                input: Vec::new(),
            };
            for frag in fragmenter.make_fragments(&msg.encode(), sync::FRAGMENT_CONTENTS_MAX) {
                client_conn.send(&frag.to_bytes()).unwrap();
            }

            std::thread::sleep(Duration::from_millis(10));

            // relay -> client: consume agent caps; decode records; reply once.
            loop {
                match client_conn.recv() {
                    Ok(Some(payload)) => {
                        let Ok(frag) = sync::Fragment::from_bytes(&payload) else {
                            continue;
                        };
                        let Some(assembled) = assembly.add(frag) else {
                            continue;
                        };
                        let Ok(frame) = ServerFrame::decode(&assembled) else {
                            continue;
                        };
                        if caps::find(&frame.caps, CAP_AGENT_FORWARD).is_some() {
                            client_agent_seen = true;
                        }
                        for cap in caps::find_all(&frame.caps, CAP_AGENT_DATA) {
                            let Ok((offset, bytes)) = caps::decode_agent_data(&cap.payload) else {
                                continue;
                            };
                            let Ok(records) = cstream.recv(offset, bytes) else {
                                continue;
                            };
                            for rec in records {
                                match rec.kind {
                                    RecordKind::Open => saw_open = true,
                                    RecordKind::Data if rec.payload == b"REQUEST" => {
                                        got_request = true;
                                        if !sent_reply {
                                            cstream.send(&AgentRecord {
                                                channel: rec.channel,
                                                kind: RecordKind::Data,
                                                payload: b"REPLY".to_vec(),
                                            });
                                            sent_reply = true;
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                        if let Some(cap) = caps::find(&frame.caps, CAP_AGENT_ACK) {
                            if let Ok(upto) = caps::decode_agent_ack(&cap.payload) {
                                cstream.ack(upto);
                            }
                        }
                    }
                    Ok(None) => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }

            // daemon side: capture the Init caps once.
            let _ = dread.read_from(daemon_end.as_raw_fd());
            while let Ok(Some(rec)) = dread.next() {
                if rec.tag == Tag::Init && daemon_init_caps.is_none() {
                    if let Some((table, _)) =
                        rec.payload.get(4..).and_then(|b| caps::decode_table(b).ok())
                    {
                        daemon_init_caps = Some(table);
                    }
                }
            }

            // consumer: collect the relay-applied reply bytes.
            let mut buf = [0u8; 64];
            if let Ok(got) = consumer.read(&mut buf) {
                if got > 0 {
                    consumer_reply.extend_from_slice(&buf[..got]);
                }
            }

            if saw_open && got_request && consumer_reply == b"REPLY" {
                done = true;
                break;
            }
        }

        // Wind the relay down, draining the daemon so its Detach write lands.
        let shutdown = ClientMessage {
            flags: sync::CLIENT_FLAG_SHUTDOWN,
            caps: caps::own_table(&[]),
            acked_frame: 0,
            rows,
            cols,
            input_base: 0,
            input: Vec::new(),
        };
        for frag in fragmenter.make_fragments(&shutdown.encode(), sync::FRAGMENT_CONTENTS_MAX) {
            let _ = client_conn.send(&frag.to_bytes());
        }
        let drain_deadline = now_ms() + 3000;
        while now_ms() < drain_deadline && !relay.is_finished() {
            let _ = dread.read_from(daemon_end.as_raw_fd());
            while let Ok(Some(_)) = dread.next() {}
            std::thread::sleep(Duration::from_millis(10));
        }
        relay.join().unwrap().unwrap();

        assert!(
            done,
            "agent round-trip did not complete: saw_open={saw_open} \
             got_request={got_request} reply={consumer_reply:?}"
        );
        let init = daemon_init_caps.expect("daemon never received an Init");
        for id in [CAP_AGENT_FORWARD, CAP_AGENT_DATA, CAP_AGENT_ACK] {
            assert!(
                caps::find(&init, id).is_none(),
                "relay-terminated agent cap {id} leaked into the daemon Init"
            );
        }
        assert!(
            caps::find(&init, CAP_SCROLLBACK).is_some(),
            "content caps must still reach the daemon (regression guard)"
        );
        std::fs::remove_dir_all(&base).ok();
    }
}
