---
status: accepted
date: 2026-06-11
---

# posh Target Grammar and Datagram Capability Table

## Abstract

This document specifies two interfaces for the posh terminal multiplexer:
the grammar by which a bare command-line argument resolves to an attach
target (a local session, an ssh host, or a session on a remote host,
scp-style `[user@]host:[group/]session`), and a backward-compatible TLV
capability table appended to the encrypted UDP datagram headers, through
which client and server negotiate protocol extensions such as exit-status
propagation. Together they define the contract for the unified
host:session namespace.

## Introduction

posh combines local persistent sessions (zmx lineage) with a roaming
remote transport (mosh lineage). Before this specification, a bare
argument was either a local session name or — when it contained `@`, `.`,
or `:` — an ssh destination, and the UDP wire format had no mechanism for
evolving without breaking mixed-version peers.

This RFC specifies (1) the **target grammar**: one namespace covering
local sessions, remote shells, and remote sessions, with deterministic
fallbacks chosen so every pre-existing form keeps its meaning; (2) the
**remote command contract**: what a conforming client executes over ssh
to reach a remote session; and (3) the **capability table**: the sole
sanctioned mechanism for extending the datagram protocol, with its
initial registry. The feature-level rationale lives in FDR 0001
(`docs/features/`); the architecture trail in
`docs/plans/2026-06-11-host-session-namespace-design.md`.

## Requirements Language

The key words "MUST", "MUST NOT", "REQUIRED", "SHALL", "SHALL NOT", "SHOULD",
"SHOULD NOT", "RECOMMENDED", "MAY", and "OPTIONAL" in this document are to be
interpreted as described in RFC 2119.

## Specification

### 1. Target grammar

A *target* is the first non-flag command-line argument when it does not
match a built-in subcommand name. Parsing MUST be total: every input
resolves to exactly one of the four target kinds below; malformed
namespace forms fall back as specified rather than erroring.

The normative model is the parser's result type:

```rust
enum Target {
    /// Bare word: local session. Strict attach — `posh <name>` errors if it is
    /// absent (FDR 0015 Phase B); `posh start` / `ph` create.
    LocalSession { name: String },
    /// `:session` / `:group/session`: explicit local.
    Local { group: Option<String>, session: String },
    /// An ssh destination with no session. Formerly the plain roaming shell
    /// (mosh form); since the FDR 0011 durable-by-default amendment
    /// (2026-09-03) the bare form errors with the host's session list, and
    /// the throwaway shell is the explicit `posh start --ephemeral`.
    /// `posh start` reads a Host target as a remote auto-id create.
    Host { user: Option<String>, host: String },
    /// `[user@]host:[group/]session`: a session on a remote host.
    RemoteSession {
        user: Option<String>,
        host: String,
        group: Option<String>,
        session: String,
    },
}
```

Resolution MUST apply these rules in order; the first match wins:

1. **Explicit local.** An argument beginning with `:` resolves to
   `Local` with the remainder parsed per rule 5. The remainder MUST be a
   valid session part (non-empty, containing no `:`) — otherwise the
   argument falls through to rule 3 (IPv6 literals such as `::1` resolve
   there to `Host` via their empty head). A bare `:` is
   `LocalSession { name: ":" }`.
2. **Bracketed host.** An argument beginning with `[` up to a matching
   `]` is a host literal (IPv6-safe). A `:suffix` after the bracket, if
   non-empty, resolves to `RemoteSession` (suffix parsed per rule 5);
   otherwise the argument resolves to `Host`. An unterminated `[` falls
   through to rule 3.
3. **First-colon split.** For an argument containing `:`, split at the
   FIRST colon into a head and a session part. If the head and session
   part are non-empty and the session part contains no `:`, the target is
   `RemoteSession` (head parsed per rule 4, session part per rule 5).
   Otherwise the argument is `Host`: an empty session part is a bare
   trailing colon and is dropped (`box:` is the host `box`); a session
   part containing `:` belongs to an IPv6 literal, so the full string is
   the host. The host token is parsed per rule 4 either way.
4. **user@ split.** Within a host token, text before the first `@` is
   the optional user; the remainder is the host.
5. **group/ split.** Within a session part, text before the FIRST `/`
   is the group, the remainder the session, both MUST be non-empty for
   the split to apply; otherwise the whole part is the session and the
   group is absent (the peer's default group applies).
6. **No colon.** An argument containing `@` or `.` resolves to `Host`;
   anything else resolves to `LocalSession`.

Examples (normative):

| Input | Target |
|---|---|
| `dev` | `LocalSession { name: "dev" }` |
| `:dev` | `Local { group: None, session: "dev" }` |
| `:grp/dev` | `Local { group: Some("grp"), session: "dev" }` |
| `box.example` | `Host { host: "box.example" }` |
| `user@box` | `Host { user: Some("user"), host: "box" }` |
| `box:dev` | `RemoteSession { host: "box", session: "dev" }` |
| `user@box:grp/dev` | `RemoteSession { user, host, group, session }` |
| `[fe80::1]:dev` | `RemoteSession { host: "fe80::1", session: "dev" }` |
| `fe80::1` | `Host { host: "fe80::1" }` (session part `:1` is malformed) |
| `::1` | `Host { host: "::1" }` (empty head, malformed session part) |
| `box:` | `Host { host: "box" }` (empty session part) |
| `[fe80::1]` | `Host { host: "fe80::1" }` |

A session name containing a literal `/` is not addressable through a
group-qualified namespace form (rule 5 takes precedence); implementations
MUST leave such names reachable via the explicit `attach` subcommand.
*Amended 2026-09-03 (FDR 0011 remote strict attach):* the explicit
`attach` subcommand now classifies a token matching the FULL
`[user@]host:[group/]session` form as a remote target; every other
token — including bare host-shaped words (`my.project`, `user@box`) and
`/`-containing names — remains a literal local name. The escape hatch
thus narrows by exactly the host:session shape: a local name containing
a `:` that completes that form is no longer addressable via `attach`.

`list` position: an implementation supporting remote listing MUST accept
a `Host`-resolving argument with a trailing `:` (e.g. `posh list box:`)
and print each remote session name prefixed with `host:` (and `group/`
where not the default), such that every printed name is itself a valid
`RemoteSession` target.

### 2. Remote command contract

To attach to `RemoteSession { user, host, group, session }`, a client
MUST execute, over ssh to `[user@]host`:

```
[locale-env-prefixes] posh-server new [-4|-6] [-p RANGE] -- posh [-g GROUP] attach SESSION [command...]
```

(`-g` is a global posh option and precedes the subcommand; trailing
arguments become the create-command, mirroring local
`posh attach <name> [command...]`.)

- The session, group, and any forwarded environment values MUST be
  shell-quoted such that arbitrary names survive the ssh hop losslessly.
- The server host MUST provide `posh-server` and `posh` on the
  non-interactive ssh PATH.
- The client then connects exactly as for a `Host` target (parsing
  `POSH CONNECT`, key in the environment). The `POSH CONNECT` line
  format is unchanged by this specification.
- Session persistence is provided solely by the session daemon on the
  remote host; the `posh-server` + inner `posh attach` pair is transport
  and MUST be treated as disposable. Concurrent attaches from multiple
  clients each create their own pair.

### 3. Datagram capability table

The encrypted payload of a posh datagram begins with a fixed header
(2-byte timestamp, 2-byte timestamp echo) followed by the direction's
message (client message or server frame), each beginning with a 1-byte
`flags` field.

Bit `0x02` of `flags` in either direction is reserved as the EXTENSION
bit:

- When clear, the message body follows the flags byte exactly as in the
  baseline (pre-capability) format.
- When set, a capability table immediately follows the flags byte, and
  the message body follows the table.

The remaining bits of `flags` are direction-specific runtime signals,
independent of the EXTENSION bit. A value MAY mean different things in
each direction (e.g. `0x04`). Currently assigned:

| Bit | Direction | Name | Meaning |
|---|---|---|---|
| `0x01` | client | `SHUTDOWN` | Client requests a clean shutdown (`Ctrl-^ .`); the server hangs up the shell and replies with shutdown-flagged frames. |
| `0x01` | server | `SHUTDOWN` | The session shell has exited; the frame carries the final state (and `EXIT_STATUS` if advertised). |
| `0x02` | both | `EXTENSION` | Reserved (above): a capability table follows the flags byte. |
| `0x04` | client | `ESCAPE` | Client requests an escape-to-shell overlay (the palette's *Shell out*, FDR 0008/0009). One-shot; the server's already-in-overlay guard makes repeats idempotent. |
| `0x04` | server | `ECHO` | The remote PTY's line-discipline ECHO is on (FDR 0006), reported per frame. |
| `0x08` | client | `LOG_ON` | Client requests the server enable its debug logging (FDR 0009, #3). One-shot; idempotent on the server. |
| `0x08` | server | `OVERLAY` | An escape-to-shell overlay is active (FDR 0008); echoed so the client stops re-requesting. |
| `0x10` | client | `LOG_OFF` | Client requests the server disable its debug logging (FDR 0009, #3). One-shot; idempotent. |
| `0x10` | server | `SERVER_LOG` | The server's debug logging is on (FDR 0009, #3), reported per frame so the client's palette shows the true state and confirms a toggle. |
| `0x20` | client | `RESYNC` | Client's diff base diverged, or a manual *Reset & resync* was requested (RFC 0006 §4; RFC 0005 `session.resync`): the server drops its acked base and answers with a `Full` keyframe. One-shot (`CLIENT_FLAG_RESYNC`, `remote/sync.rs`). |
| `0x20` | server | `WEDGE` | The server's organic wedge watchdog has an active capture episode (a session stall it auto-captured); reported per frame — rides heartbeats, so it reaches the client mid-stall — so the client raises a sticky "stall detected" banner. Cleared on recovery. |

The capability table is:

```
count: u8
entries: count × ( id: u8, len: u8, payload: len bytes )
```

- A receiver MUST skip unknown ids using `len`.
- A sender MUST NOT set the EXTENSION bit when the table is empty.
- Senders SHOULD include their table in every message (the protocol is
  connectionless; no handshake state exists). Receivers MUST NOT assume
  a capability persists across messages beyond the most recently
  received table from the peer.
- A receiver that has never seen the EXTENSION bit from its peer MUST
  treat the peer as baseline and MUST NOT send capability-dependent
  payloads it could misparse. (Capability *entries* themselves are
  always safe to send once the peer has sent any table, and are safe in
  the sender's own table regardless, since unknown ids are skipped.)
- **Amendment (RFC 0014): unsolicited state-bearing entries.** The
  request/answer discipline above (an entry is attached while the peer's
  most recent message asked for it, so steady-state cost is zero once
  held) presumes the *consumer* can ask. Where the consumer is the
  serving side — which cannot request from a client that has not offered
  — a registry entry MAY be declared **unsolicited**: the sender attaches
  it without a request. An unsolicited entry MUST be display/diagnostic
  data that never gates behavior, MUST be sent on the first message of a
  connection and after any resync, MUST be re-sent on change, and MUST
  bound its steady-state cost by a stated heartbeat cadence and a stated
  per-second cap in its defining RFC. Its registry row MUST say
  "unsolicited". Ids 16–18 are the first such entries.

#### Capability registry

| id | Name | Direction | Payload | Meaning |
|---|---|---|---|---|
| 0 | `PROTOCOL_VERSION` | both | 1 byte | Meta escape hatch: the version of the post-table format. Currently 1. A future value > 1 MAY redefine everything after the table; receivers seeing a higher version than they implement MUST fall back to baseline interpretation of the body. |
| 1 | `EXIT_STATUS` | both | client: 0 bytes; server: 1 byte | Client entry (empty payload) advertises understanding. A server MUST NOT send the entry unless the client advertised it; when sent, it MUST appear on shutdown-flagged frames and its payload is the session command's shell-style exit code (`WEXITSTATUS`, or 128+signal). A client receiving it MUST exit with that code after the shutdown handshake. |
| 2 | — | — | — | Reserved for `TERM_FEATURES` (see below); not yet allocated. |
| 3 | `SCROLLBACK` | both | client: 1 byte; server: 0 bytes | Scrollback sync (RFC 0002 §1). Client entry's byte requests a ring depth in units of 256 rows (`0` = server default) and advertises understanding of the `BODY_SCROLLBACK` frame body; the server entry (empty) acknowledges it will emit them. |
| 4 | `MORPH` | both | empty | Incremental frame sync (#15). Client entry advertises understanding of the `BODY_MORPH` forward-escape-delta body (sent only behind the `POSH_FRAMESYNC=morph` opt-in); the server emits Morph bodies only when the peer advertised this, with a `Full` keyframe always the fallback. |
| 5 | `BASE_SUM` | both | empty | Base-integrity checksums (RFC 0006). Client entry advertises that it verifies a `BODY_DIFF_SUM`/`BODY_MORPH_SUM` body's diff base against its own held dump before applying, re-acking + requesting a resync on a mismatch; the server emits the checksummed variants only when the peer advertised this. |
| 6 | `AGENT_FORWARD` | both | empty | **RETIRED by RFC 0011 §7**; id permanently reserved, MUST NOT be reassigned. Implementations of RFC 0011 MUST NOT send it; agent forwarding moved to `agent` channels (RFC 0011 §5). Baseline (pre-RFC-0011) meaning, still valid on an unenveloped connection: SSH agent forwarding (FDR 0004) — sender participates in agent forwarding on this connection; neither side sends `AGENT_DATA`/`AGENT_ACK` until it has seen this from the peer. |
| 7 | `AGENT_DATA` | both | `u64` offset + ≤247 bytes | **RETIRED by RFC 0011 §7**; id permanently reserved, MUST NOT be reassigned. Baseline meaning: one contiguous chunk of the sender's agent byte stream (FDR 0004) — a big-endian `u64` stream offset followed by up to 247 payload bytes. Multiple entries MAY appear per message; their offsets MUST be contiguous within the message. |
| 8 | `AGENT_ACK` | both | `u64` | **RETIRED by RFC 0011 §7**; id permanently reserved, MUST NOT be reassigned. Baseline meaning: cumulative ack of the peer's agent stream (FDR 0004) — a big-endian `u64`, one past the last contiguous byte received. |
| 9 | `LOSSY` | client | empty | Lossy-relay marker (RFC 0008 §3, the Phase 3 frame relay). Client entry: "I relay your frames onto a lossy link, so do NOT self-ack me — advance my diff base only on a `FrameAck`." Each new frame supersedes the last unacked one, so the sender keeps O(1) retransmit state. |
| 10 | `SCROLLBACK2` | both | client: 10 bytes; server: 2 bytes | Scrollback stream v2 (RFC 0009 §1): scrollback leaves the visible-frame sequence and gains its own cumulative ack. Client payload: ring-depth `u8` (256-row units, `0` = server default), epoch `u8`, acked-rows `u64` LE. Server payload: `{0x02, epoch u8}` acknowledging v2 and naming the current epoch. |
| 11 | `KITTY_KEYBOARD` | client | 1 byte | Kitty keyboard capability of the client's real terminal (RFC 0010). Payload low 5 bits carry the progressive-enhancement flag set the outer terminal supports; `0` = protocol supported but no flags; absence = unknown. The server answers the in-session app's `CSI ? u` from the conservative intersection across frame clients. |
| 12 | `COALESCE` | client | empty | Local write-buffer coalescing (posh#137). Client entry: a local stream-socket client that is NOT self-acked (base advances only on its `FrameAck`) but keeps plain local semantics (DumpDiff, no `BASE_SUM`) — distinct from `LOSSY`, which also selects Morph/base-sum/lossy-scrollback. The daemon truncates a still-un-sent trailing visible frame and re-encodes the latest against the acked base, bounding a burst below the per-client backlog cap. Runtime-toggleable via the `FrameAck` COALESCE_OFF flag. |
| 13 | `SERVER_IDENT` | both | client: empty; server: 15–175 bytes | Server identity (RFC 0013 §1): fmt byte, pid `u32` LE, start-time `u64` LE, then length-prefixed version and git-sha strings. Client entry requests it (re-sent until held, and after a resync); the server attaches its identity while requested — the always-available half of server introspection. |
| 14 | `SERVER_STATE` | both | client: empty; server: `ServerDiag` | On-demand server state (RFC 0013 §2): the RELEASED request id for the `ServerDiag` payload experimental `DIAG` (224) carries in a debug posture. Answered under the id the client requested with; new consumers MUST use this id (posh#150). |
| 15 | `SESSION_ACTIVITY` | both | client: empty; server: 3–259 bytes | Session activity label (RFC 0013 §5): fmt byte, then length-prefixed foreground-process command and terminal title. Client entry requests it on every message (no window — RFC 0013 §5.2 as amended 2026-09-09, posh#193); the daemon (or a standalone server) attaches it to the first visible frame after the request and again only on change, and a relay/bridge forwards request and answer unchanged. Also carried in enumeration (`posh list`, the mux status line) so a session is selectable without attaching. |
| 16 | `CLIENT_IDENT` | client | 15–175 bytes | Client identity (RFC 0014 §1): same layout as id 13's server payload. **Unsolicited**: sent on the first message of a connection, after any resync/reconnect, and at a slow cadence; forwarded unchanged by a relay/bridge so the daemon holds the ORIGINATING client's identity. A server MUST NOT send it. |
| 17 | `CLIENT_STATE` | client | ≥ 37 bytes | Client echo/transport state (RFC 0014 §2): fmt byte, echo model in effect, escalation-control and gate bit sets, codec, SRTT/RTO, the sender's escalation thresholds, and prediction outcome counters. **Unsolicited** (the amendment above): sent on connect, on any non-counter change, and at a 5 s heartbeat, ≤ 1/s; grows by appending (a reader keeps the `0x01` prefix). Display/diagnostic only — never gates behavior. |
| 18 | `CLIENT_UPSTREAM` | client | 4–4100 bytes | Enclosing-session client lines (RFC 0014 §5). **Unsolicited**, sent once on `Tag::Init`: a local attach made inside a session forwards the outer session's status-socket client lines as opaque text so the inner daemon can show what the outer session is viewed through. Expected to be subsumed by FDR 0012's collapse path; retained for intentional nesting. |
| 19 | `EXIT_CAUSE` | server | 1–2 bytes | Why the session ended (posh#194, allocated 2026-09-09): a kind byte — `1` the shell exited, `2` `posh kill`, `3` the daemon was signaled (the signal number follows), `4` the daemon failed — attached next to `EXIT_STATUS` on shutdown-flagged frames whenever the origin knew (a session daemon reports it to its relay / M2 bridge as the IPC `ExitCause` record ahead of `Exit`; a standalone server sends `1` for its own shell's exit). Unsolicited and display only: a viewport's "session … killed (posh kill, status N)" notice. An unknown kind is ignored. |
| 20 | `SESSION_KIND` | server | 1 byte | The session's kind (session-stack UX design 2026-09-21 §1, allocated 2026-09-21): one byte — `0` unknown, `1` anonymous (a `:+` / picker create-new auto-id session), `2` named, `3` system (reserved) — attached by a session daemon to the same visible frame as a client's FIRST `SESSION_ACTIVITY` (id 15) answer and never again: a session's kind is fixed at create time. A relay / M2 bridge forwards it unchanged; a standalone server (an ephemeral shell, no daemon) never sends it. Unsolicited beyond the id 15 request and display / viewport-policy only (the FDR 0016 stack, the leave prompt); an old client ignores the id, and an unknown byte reads `unknown`. |
| 21 | `PUSH_CMD` | both | empty | The push-cmd offer (RFC 0016 §2, allocated 2026-09-23), a request/answer pair like `SESSION_ACTIVITY`'s: a client that can push sends it on Init (a roaming client also on every message carrying its id 15 request); a daemon answers it once, on the first visible frame carrying an id 15 answer, to a connection that asked. An M2 bridge forwards the client entry to the daemon; a relay MUST NOT (it cannot report a re-home, ADR 0007), so a relayed client is never offered it. Gates only whether the palette offers *Push shell*. |
| 22 | `PUSH_CMD_REQUEST` | client | ≥ 8 bytes | A push-cmd request (RFC 0016 §3, allocated 2026-09-23): a nonzero big-endian `u64` token, then a reserved command field no sender uses yet (ignored by a reader that does not implement it). The daemon serves each token once, creates the session, seeds it with the token, and re-homes the requesting connection (RFC 0008 §3.1). Forwarded by an M2 bridge, never by a relay. |
| 23 | `PACED` | client | ≥ 1 byte | Paced delivery (RFC 0008 §3.2, allocated 2026-10-06): a version byte (`1`); later versions append fields a reader ignores. Sent by a viewport that asks the session daemon to decide what to send at send time — at most one fresh visible frame per send opportunity, built from the terminal as it is then. Sent on `Tag::Init`; a roaming viewport carries it on every message, and an M2 bridge carries the first one's entry into the daemon Init; a relay does not (ADR 0007), so a relayed viewport is unpaced. A server MUST NOT send it. |
| 24 | `SCROLLBACK2_EXTENT` | both | client: ≥ 1 byte; server: ≥ 18 bytes | The scrollback v2 extent (RFC 0009 §3.1, allocated 2026-10-06). The client sends a version byte (`1`) asking for it: Init-persistent on the session socket, carried into the daemon Init by an M2 bridge, never by a relay (ADR 0007). The server sends `{version u8 = 1, epoch u8, avail_rows u64 LE, evicted_upto u64 LE}` on every frame carrying its `SCROLLBACK2` (id 10) entry, to a client that asked: the rows its epoch holds, and the row below which it will send no body of that epoch again. Readers ignore trailing bytes; a payload that is too short or names version `0` is ignored. Its own id because id 10's server entry is read exact-length. |
| 25 | `TCP_FORWARD` | both | client: empty; server: 1 byte | TCP forwarding (RFC 0017 §7, allocated 2026-12-24). Client entry (empty payload) asks whether the server serves `forward` channels (RFC 0011 kind 2); a mux daemon sends it wherever it sends the `SERVER_IDENT` request. Server entry answers that it does, on the frame that carries its identity; the byte is the version of the RFC 0017 payload (`1`). A server that predates RFC 0017, or whose host refuses the kind, answers with its identity alone, and the client then MUST NOT open `forward` channels. |
| 26 | — | — | — | Held for `SINK` by RFC 0018 (proposed); not allocated until that document is accepted. |
| 27 | `AGENT_SERVICE` | client | 1 byte | The client's agent service state (RFC 0011 §5.1, allocated 2026-12-28, posh#273): `1` on, `2` off because no session is associated (the RFC 0011 §5 serviceability bound), `3` off because the endpoint forwards no agent. **Unsolicited**: a mux daemon sends it on every connection heartbeat (the reserved session channel, at the 3 s heartbeat cadence, ≤ 1 per heartbeat) and on a change at once. Diagnostic only — it never changes how agent channels are handled; the host reports and records it so a refused agent request names its cause. An unknown byte reads as not said. A server MUST NOT send it. |
| 28–223 | — | — | — | Unassigned; allocate sequentially via this registry. |
| 224–255 | — | — | — | Reserved for experiments; MUST NOT appear in released builds. |

`TERM_FEATURES` (outer-terminal facts such as color depth and kitty
protocol support, advertised client → server so the server-side terminal
model can answer queries honestly) is anticipated for id 2 but is NOT
specified by this document.

## Security Considerations

- The capability table is inside the AEAD-sealed payload; it is
  authenticated and confidential to the same degree as all session data.
  A forged table cannot be injected without the session key.
- Table parsing MUST be bounds-checked: `count` and each `len` are
  attacker-controlled (by an authenticated peer) and a malformed table
  MUST cause the message to be discarded, not a panic or over-read.
  Total table size is bounded by the datagram size.
- The remote command contract interpolates names into a shell command
  line; conforming clients MUST apply the shell-quoting requirement of
  section 2 to every interpolated value. The quoting function is shared
  with the existing locale forwarding (see `remote/sshwrap.rs`).
- Rule-based target fallbacks mean a typo in a session part can resolve
  to a `Host` and open an ssh connection (e.g. `box:` instead of
  `box:dev`); ssh's own host authentication is the boundary there.

## Conformance Testing

Wire-level and grammar requirements are covered by the cargo test suite
(`crates/posh`): a table-driven test over the normative examples above
MUST exist for `Target::parse`, and capability-table tests MUST cover
the encode/decode roundtrip, unknown-id skip, malformed-table rejection,
and the four-way version-skew matrix (baseline/extended × client/server).
End-to-end behavior (exit status across the transport, the composed
remote attach) is covered by the pty integration tests in
`crates/posh/tests/`. A `zz-tests_bats/` conformance suite with binary
injection via `bats-emo` (`require_bin POSH posh`) is the intended home
for cross-implementation CLI conformance once one exists; until then the
cargo suite is normative.

## Compatibility

- Every pre-existing argument form resolves identically under the new
  grammar (rules 3 and 6 reproduce the prior heuristic for all inputs
  that were previously meaningful).
- Baseline peers (no EXTENSION bit) interoperate with extended peers in
  all four combinations; extended behavior degrades to baseline, never
  corrupts. There is no flag day.
- `POSH CONNECT`, the session IPC (`Tag` frames), and the ssh bootstrap
  are unchanged.
- Future datagram-protocol changes MUST use the capability table (new
  registry entries) or, for incompatible redesigns, a `PROTOCOL_VERSION`
  bump — ad-hoc format changes are non-conformant.

## References

- FDR 0001: Unified host:session namespace (`docs/features/`).
- ADR 0001: macOS/Linux libc portability (`docs/decisions/`) — platform
  constraints on the transport implementation.
- Design trail: `docs/plans/2026-06-11-host-session-namespace-design.md`.
- [RFC 2119] Key words for use in RFCs to Indicate Requirement Levels.
- mosh: Winstein & Balakrishnan, "Mosh: An Interactive Remote Shell for
  Mobile Clients" (USENIX ATC 2012) — the transport lineage.
