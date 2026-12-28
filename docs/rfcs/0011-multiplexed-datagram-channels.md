---
status: experimental
date: 2026-07-20
---

# posh Multiplexed Datagram Channels

## Abstract

This document specifies a channel envelope for the posh AEAD-UDP transport, so
that one connection between a client host and a remote host carries many
independent streams — every session's frame/input traffic and every forwarded
SSH-agent connection — instead of one connection per session plus an agent
side-channel welded to each. It defines the envelope's placement in the existing
layering, a self-describing `u64` channel identifier that both peers allocate
from without collision, the channel lifecycle, the agent channel payload that
replaces the `CAP_AGENT_*` capability entries, and the fragment reassembly rules
multiplexing requires. It amends RFC 0008 and retires three RFC 0001 capability
ids.

## Introduction

posh opens one AEAD-UDP connection per remote session, and carries SSH agent
forwarding as capability entries riding on that session's frame stream (FDR
0004). Two consequences motivate this specification.

**The agent endpoint has no stable owner.** Because the agent stream is welded
to a session's event loop, N concurrent connections to a host produce N agent
endpoints contesting one well-known path, `<base>/agent/sock`, through a symlink
election. The election is racy: posh#136 reports agent operations intermittently
failing while a healthy, active connection exists. The shipped
relinquish-on-inactive refinement removed the starvation but left a measured
9.9 s window per handoff — two independent 5 s maintenance ticks — during which
the path resolves to an endpoint that fast-fails, then vanishes entirely. (The
posh#152 interim repoint-on-release has since zeroed that window's common
case; it remains an election among per-connection processes.) FDR 0014 exists
to close the window by construction rather than narrow it.

**Every session pays a full connection.** Each attach re-runs the ssh bootstrap
(the dominant connect latency) and adds a NAT binding, a heartbeat, and an
independent roaming state. github #54 scoped a per-destination mux daemon as the
ControlMaster analog; it was closed as a decision without an implementation or a
design document.

Both follow from the same missing primitive: the transport cannot express more
than one stream. This RFC supplies it. The ownership fix falls out — with one
connection per client-host pair, one endpoint owns the agent path because there
is only one endpoint — and the connection-sharing win becomes a migration rather
than a redesign.

Scope. This document specifies the wire contract only: the envelope, the
identifier, the lifecycle, and the agent payload. The mux daemon's process
model, lifetime, and local IPC (github #54) and the feature-level agent
behaviour (FDR 0014) are specified in their own records.

## Requirements Language

The key words "MUST", "MUST NOT", "REQUIRED", "SHALL", "SHALL NOT", "SHOULD",
"SHOULD NOT", "RECOMMENDED", "MAY", and "OPTIONAL" in this document are to be
interpreted as described in RFC 2119.

## Specification

### 1. Envelope placement

The transport layering before this document is:

    UDP datagram
      └─ Connection: AEAD seal (24 B) + timestamps (4 B), sequence, roam pinning
        └─ Fragment: 10-byte header (u64 instruction id, u16 final-bit|number)
          └─ ClientMessage | ServerFrame

This RFC inserts the channel envelope **between fragment reassembly and the
message**, so a fragmented instruction belongs wholly to one channel:

    UDP datagram
      └─ Connection
        └─ Fragment
          └─ Channel envelope  ← this document
            └─ ClientMessage | ServerFrame | agent-channel payload

- A sender MUST prepend the envelope to the message and fragment the result; the
  envelope is therefore carried once per instruction, not once per datagram.
- A receiver MUST reassemble the instruction before interpreting the envelope.
- Implementations MUST NOT place channel information in the fragment header.

Rationale (informative): placing the envelope above fragmentation costs 9 bytes
per instruction rather than per datagram, and no participant needs to route
before reassembly — the RFC 0008 §3 relay terminates and re-seals rather than
forwarding raw fragments, so pre-reassembly routability buys nothing here. The
cost is that fragments of one instruction cannot interleave with another
channel's *within that instruction*; §4 bounds the resulting head-of-line
exposure.

### 2. The envelope

    +---------+--------------------+--------------------------+
    | ver: u8 | channel: u64 (LE)  | payload (message bytes)  |
    +---------+--------------------+--------------------------+
    0         1                    9

- `ver` MUST be `0x01` for this specification. A receiver seeing any other value
  MUST discard the instruction and MUST NOT attempt to interpret the payload. It
  SHOULD record the event; it MUST NOT tear down the connection on a single
  occurrence.
- `channel` is the channel identifier defined in §3, little-endian to match the
  existing message field encoding.
- `payload` is the encoded message, whose interpretation is determined by the
  channel's kind (§3.2).

The envelope is symmetric: both peers send and receive it on every instruction
once negotiated (§6).

### 3. Channel identifiers

A channel identifier is a `u64` partitioned so that it is **self-describing**: a
receiver learns the initiator and the kind from the identifier alone, without
consulting connection state. This is required because a channel's OPEN may be
lost or reordered on the datagram transport (§3.3).

    bit  0      : initiator  — 0 = client-initiated, 1 = server-initiated
    bits 1..7   : kind       — 7-bit channel kind (§3.2)
    bits 8..63  : ordinal    — 56-bit sequence within (initiator, kind)

#### 3.1 Allocation

- Each peer MUST allocate identifiers only from the space whose initiator bit
  matches its own role, and MUST NOT allocate from the peer's space.
- Ordinals MUST start at `1` and increase monotonically within each
  `(initiator, kind)` pair. Ordinal `0` is RESERVED.
- Identifier `0` (client, kind `0`, ordinal `0`) is RESERVED for
  connection-level control and MUST NOT carry channel data. This document
  defines no connection-level control messages; the identifier is reserved so a
  future revision may add them without a flag day.
- A peer MUST NOT reuse an ordinal within the lifetime of a connection, even
  after the channel closes. 2^56 ordinals per kind make exhaustion unreachable
  in practice; an implementation that somehow exhausts a space MUST fail the
  connection rather than wrap.

Rationale (informative): a single partitioned space is preferred over SSH's
paired sender/recipient channel numbers. Both solve the same problem — two peers
allocating without collision — but posh genuinely needs bidirectional initiation
(the client opens session channels; the *server* opens agent channels, since a
forwarded agent connection is accepted on the remote host and announced toward
the client), and the partitioned space achieves that without a per-channel
translation table or an open/confirm round trip. This is the QUIC
stream-identifier approach.

#### 3.2 Channel kinds

| Kind | Name | Payload | Initiator |
|---|---|---|---|
| 0 | `session` | `ClientMessage` / `ServerFrame` | client |
| 1 | `agent` | agent-channel payload (§5) | server |
| 2 | `forward` | forward-channel payload (RFC 0017 §2), one TCP connection per channel; added by RFC 0017 (2026-12-24) | client |
| 3..127 | — | RESERVED | — |

- A receiver encountering a RESERVED kind MUST discard the instruction and
  SHOULD respond with a CLOSE (§3.3) for that identifier. It MUST NOT treat an
  unknown kind as a connection error.
- A peer MUST NOT open a channel of a kind whose defined initiator is not its
  own role.

#### 3.3 Lifecycle

Channels are opened implicitly and closed explicitly.

- The first instruction a peer sends on a not-yet-seen identifier from its own
  space OPENS that channel. There is no separate open handshake and no
  confirmation.
- An OPEN-bearing instruction MUST carry the channel's binding parameters in its
  payload (for `session`, the RFC 0001 target the channel attaches to; for
  `agent`, the OPEN flag of §5). Subsequent instructions MUST NOT repeat them.
- Because a datagram may be lost, a sender MUST retransmit the OPEN-bearing
  instruction until the channel's own reliability mechanism confirms delivery.
  Each kind supplies that mechanism: `session` uses `frame_num`/`acked_frame`,
  `agent` uses the cumulative offsets of §5.
- A receiver MUST treat a duplicate OPEN for an already-open identifier as a
  retransmission, not an error.
- A peer closes a channel it no longer needs by sending a CLOSE for that
  identifier, expressed per kind (§5 for `agent`; `CLIENT_FLAG_SHUTDOWN` and the
  existing exit-status path for `session`).
- A receiver MUST discard instructions on a closed identifier.

Carrying the RFC 0001 target identity in the OPEN — rather than in every
envelope — is deliberate. It keeps full addressing expressible in the existing
grammar while keeping the steady-state envelope compact. A future revision that
needs relay-routable datagrams can extend §2 without changing §3.

Roaming is connection-level (informative): the peer-address re-pin adopts the
source of the newest authentic datagram for the whole connection, so every
channel roams together and no per-channel address state exists.

#### 3.4 Limits

- An implementation MUST bound the number of concurrent channels per kind and
  MUST refuse (CLOSE) rather than allocate past the bound. The current agent
  bound (`MAX_AGENT_CHANNELS`, 8 per connection) becomes the `agent` kind's
  per-connection bound.
- An implementation MUST bound total buffered bytes across all channels.

### 4. Fragment reassembly under multiplexing

Multiplexing invalidates the single-instruction-in-flight assumption of the
existing reassembly buffer, which discards a partial assembly whenever a
fragment bearing a different instruction id arrives. Under multiplexing, a
session frame and an agent chunk in flight together would each destroy the
other's reassembly.

- A receiver MUST maintain reassembly state for multiple concurrent instruction
  ids, keyed by the fragment header's `id`.
- A receiver MUST NOT discard a partial assembly solely because a fragment
  bearing a different `id` arrived.
- A receiver MUST support at least 4 concurrent assemblies, MUST bound the total
  bytes buffered across them, and MUST evict least-recently-updated assemblies
  when a bound would be exceeded.
- The existing per-instruction fragment cap (`MAX_FRAGMENTS`) and the
  malformed-fragment rejection rules are unchanged and apply per assembly.

This requirement is independent of the envelope: instruction ids are already
unique per instruction, so the fix is in the receiver's bookkeeping alone. It is
nonetheless NORMATIVE here, because an implementation that adopts the envelope
without it will corrupt reassembly rather than degrade.

#### 4.1 Sender interleaving

§1 bounds head-of-line blocking *within* one instruction; nothing above bounds
how long a sender's queue discipline can starve a channel. Keystroke-to-paint
latency is the transport's core deliverable, and §5 removes the retired
capability entries' ~59 KB per-message ceiling on agent data, so an
unconstrained sender could park a session frame behind an arbitrarily large
agent burst.

- A sender with instructions pending on more than one channel SHOULD interleave
  them rather than drain one channel's queue first, and SHOULD send pending
  `session`-kind instructions before bulk `agent` data.
- A sender SHOULD bound the encoded size of a single `agent` instruction so
  that no session frame waits behind more than one maximal instruction; a bound
  in the low tens of kilobytes preserves the pre-envelope latency profile.

These are SHOULDs, not MUSTs: violating them degrades latency, never
correctness, and the right discipline may become congestion-control policy
(§9.2) rather than a fixed rule here.

### 5. Agent channels

Agent forwarding before this document nests two multiplexers: individual
forwarded agent connections are addressed by a `u32` inside an `AgentRecord`,
those records are framed into one cumulative byte stream per connection, and
that stream is carried in `CAP_AGENT_DATA` entries on the session's messages —
each entry limited to 247 bytes by the capability table's `len: u8` budget.

This document collapses the two into one. **Each forwarded agent connection is
its own `agent` channel.** The record framing and its `channel` field are
removed; the mux channel identifier replaces them.

The payload of an `agent` channel instruction is:

    +----------+------------------+------------------+---------------+
    | flags:u8 | send_base:u64 LE | recv_ack: u64 LE | data: bytes   |
    +----------+------------------+------------------+---------------+
    0          1                  9                  17

- `flags` bits: `0x01` OPEN, `0x02` CLOSE, `0x04` FAIL. Remaining bits are
  RESERVED and MUST be zero; a receiver MUST ignore instructions with unknown
  bits set rather than guess.
- `send_base` is the offset of the first byte of `data` within this channel's
  cumulative outbound stream.
- `recv_ack` cumulatively acknowledges the peer's stream on this channel.
- Reliability is per channel: a sender MUST retransmit unacknowledged bytes, and
  a receiver MUST deliver bytes to the agent socket in offset order.
- OPEN MUST be set on the first instruction of a channel and MUST NOT be set
  thereafter. CLOSE and FAIL MUST be terminal; a receiver MUST close the
  underlying socket on either and MUST discard subsequent instructions.
- FAIL signals that the far end could not service the connection (no reachable
  agent, refused, or a limit from §3.4). A receiver MUST surface it to the local
  agent client as a closed socket, so the request fails rather than hangs.
- **An OPEN carries no intent, and MUST NOT be reported to the user as agent
  use.** It means something connected to the forwarded socket, not that anything
  asked for a key — a channel may open and close having requested nothing. A
  consumer presenting agent activity (FDR 0004's per-request notice) MUST derive
  it from the channel's first *request*, classified from the agent protocol's
  `[u32 BE length][u8 type]` header, and MUST distinguish a signature
  (`SSH_AGENTC_SIGN_REQUEST`) from a key listing
  (`SSH_AGENTC_REQUEST_IDENTITIES`). Notifying on OPEN instead is what let a
  liveness probe masquerade as a real key use, and let an uninteresting event
  consume a shared rate-limit slot so genuine signatures went unreported
  (posh#147).

- **Agent serviceability is bound to live sessions.** Decoupling agent
  channels from any *particular* session MUST NOT extend agent exposure beyond
  *every* session: while a connection carries no open `session` channel, an
  endpoint MUST NOT open new `agent` channels (it MUST answer attempts with
  FAIL) and MUST close any still open. This holds exposure to the union of
  session lifetimes — no worse than the pre-envelope contract, where the agent
  stream died with its session. FDR 0014 MAY define alternative
  session-association policies with an equivalent exposure bound (a connection
  whose associated sessions ride adjacent connections, as in the mux design's
  M1 shape; or an explicitly opt-in standing connection); until one is
  specified there, the session-channel-bound behaviour is the only conforming
  one. FDR 0014 has specified both: the M1 session-ref policy, and the
  operator's keep (`posh agent keep`, 2026-12-28), a named opt-in that
  always has an end.

Consequences (informative): agent data is now fragmented like any other payload
rather than chunked into 247-byte capability entries (`AGENT_DATA_MAX`), which
removes the per-message ceiling those entries impose — the table's `count: u8`
caps one message at `MAX_AGENT_DATA_CAPS` entries, about 59 KB of agent bytes,
with the remainder deferred to a later message. An agent channel no longer
depends on any *particular* session's lifetime — it survives a session
detaching and reattaching — but not on no session at all (the serviceability
bound above).

#### 5.1 Agent service state (2026-12-28, posh#273)

A FAIL says only that a request was refused; the host whose consumer was
refused cannot tell "no session is open on the client" from a fault. So a
client that enforces the serviceability bound SHOULD say, on its connection
heartbeat (the `ClientMessage` on the reserved session channel, ordinal 1),
which state it is in, as the capability entry `AGENT_SERVICE` (id 27, RFC 0001
§4.2), one byte:

| byte | state | meaning |
|---|---|---|
| 1 | `on` | a session is associated and an agent is forwarded: OPENs are serviced |
| 2 | `off-no-session` | no session is associated (the serviceability bound): every OPEN is answered FAIL |
| 3 | `off-no-agent` | the endpoint forwards no agent at all: every OPEN is answered FAIL |

- A client that sends it MUST send it on every heartbeat, and SHOULD send a
  heartbeat at once when the state changes, so the host's view lags by at
  most one round trip.
- A receiver MUST treat an unknown byte as "not said" rather than guess, and
  MUST NOT change what it does with agent channels because of this entry:
  it is diagnostic only. The client's FAIL remains the enforcement.
- A server never sends it. A server that predates this section ignores the
  entry (an unknown capability), and a client that predates it never sends
  one; the host then reports the state as unknown.

The posh host keeps the last state it was told, with the time an agent reply
last came back from the client and how its endpoint ended, in
`agent/<stem>.state` beside its socket, so the cause can still be named after
the endpoint has exited (FDR 0014, posh#273; `posh agent status`).

### 6. Negotiation

This envelope is not backward compatible: a baseline peer would parse `ver` as a
flags byte and the identifier as a capability table. It MUST therefore be
selected before any datagram is sent, and MUST NOT be negotiated in band.

- The client MUST select the protocol when it invokes the remote server through
  the ssh bootstrap, by explicit command-line argument.
- A remote server invoked WITHOUT that argument MUST speak the baseline
  (unenveloped) protocol.
- A peer MUST NOT change protocol for the lifetime of a connection.
- A local mux endpoint's IPC socket MUST carry a version stamp; a client
  encountering a mismatch MUST start a fresh endpoint and let the old one drain,
  rather than negotiate down.

Because the client controls the remote server's invocation, and a fresh
invocation accompanies every bootstrap, version skew across the datagram
transport is not reachable by construction; the stamp above covers only the
long-lived local endpoint.

### 7. Amendments to RFC 0008 and RFC 0001

**RFC 0008 §3** states that agent forwarding "remains the relay's
`srv-<pid>.sock` + `agent/sock` symlink mechanism (FDR 0004), unchanged by this
document," and its §4 capability-scope table lists ids 6/7/8 as transport
capabilities terminated by the relay. Both are amended:

- Agent forwarding MUST use `agent` channels (§5). The symlink election is
  REMOVED.
- With one connection per client-host pair, exactly one endpoint on the remote
  host serves the forwarded agent. `<base>/agent/sock` MUST therefore be a bound
  socket owned by that endpoint, NOT a symlink to a per-process socket. Neither
  peer performs takeover, liveness probing of a sibling, or election.
- The bound-socket ownership above is conditional on the one-connection
  property, which the envelope alone does not provide. An implementation that
  guarantees sole agent-capable ownership of the client-host-to-destination
  relationship — a per-destination mux endpoint (github #54) or equivalent —
  MAY bind `agent/sock` directly and MUST then perform no election. Any other
  implementation MUST retain the FDR 0004 election (with the `agent` channels
  of §5 as its wire carriage): binding without the guarantee would hand
  `agent/sock` to the first binder until process death, turning today's
  bounded handoff outage into an unbounded one when that binder's client
  roams away.
- The relay MUST still terminate agent traffic rather than pass it to the
  session daemon; the RFC 0008 security boundary (the daemon never brokers key
  material) is unchanged.

**RFC 0001 §3** capability ids `6` (`AGENT_FORWARD`), `7` (`AGENT_DATA`) and `8`
(`AGENT_ACK`) are RETIRED by this document. Implementations of this
specification MUST NOT send them. The ids MUST NOT be reassigned, so that a
baseline peer's entries remain unambiguous.

### 8. Known limitation: two client hosts, one remote host

Single ownership of `<base>/agent/sock` (§7) holds for connections originating
from one client host, which is the posh#136 case. It does NOT hold when a user
reaches the same remote account from two *different* client hosts: each has its
own mux connection, so two endpoints again contest one path, and which agent
should answer becomes a policy question this document does not settle.

Implementations MUST NOT claim stable ownership in that configuration. An
implementation encountering a bound `<base>/agent/sock` owned by a live peer
endpoint MUST NOT unlink or take it over; it SHOULD report the condition and
proceed without forwarding. Resolving the multi-client-host case — by
per-client-host sub-paths, an explicit policy, or an election among long-lived
mux endpoints — is deferred to FDR 0014, and is DECIDED there (ratified
2026-07-28): a most-recently-active election among mux endpoints on stable
per-client-host sockets, with event-driven handoff. The safe behaviour above
remains the rule for any implementation not participating in that election.

### 9. Deferred transport mechanisms

This document specifies multiplexing. It deliberately does not specify four
transport mechanisms a multi-stream connection would ordinarily carry. Each is
recorded here because this document changes how much they matter, and because
retrofitting any of them MUST NOT require a second flag day.

#### 9.1 Selective acknowledgement

Acknowledgement in posh is cumulative throughout — `acked_frame`, `input_base`,
and the `recv_ack` of §5. That is correct for the `session` kind, whose payload
is a state synchronization rather than a stream: loss is repaired by sending a
newer diff against the last acked base, never by retransmitting stale content.

It is not obviously correct for the `agent` kind, which IS a byte stream: a
single lost datagram costs retransmission from the cumulative base. QUIC
addresses this with acknowledgement ranges.

A future revision MAY define range-based acknowledgement for stream-shaped
kinds. It MUST do so behind a `ver` bump or a new kind rather than redefining
§5's payload in place. Until then, implementations MUST NOT assume `recv_ack`
carries anything other than cumulative semantics.

Tracked as posh#142.

#### 9.2 Congestion control

posh paces sending off its RTT estimate and applies an RTO; it has no congestion
window, no slow start, and no loss response beyond retransmission. That is a
deliberate inheritance from mosh, and sound on mosh's premise: a screen diff is
bounded-rate, so there is little to control.

This document weakens that premise. One connection now carries agent traffic,
scrollback, and an arbitrary number of sessions — materially more bulk-shaped
than one terminal.

**RESOLVED 2026-08-05, by measurement** (`just debug-mux-load`, the
`remote/loadprobe.rs` harness: real transport through an in-process
delay/loss/bottleneck-queue relay; posh#143). Congestion control is
REQUIRED — the silence would have shipped collapse:

- On a clean uncongested path the §4.1/§5 machinery is ack-clocked and
  benign: measured 2,476 KB/s against the analytic 8×32 KiB-per-RTT
  ceiling, retransmit ratio 1.008. The hard bounds ARE what clocks
  throughput there.
- On a constrained path (1 Mbit/s, 64 KiB bottleneck queue, 150 ms, 1%
  loss) the fixed-rate re-offer of every channel's unacked window
  collapses the link: 27% utilization (34 KB/s of 125 KB/s), retransmit
  ratio 10×, thousands of queue drops, RTO pinned at its clamp. With a
  large queue instead (512 KiB, no loss) the same load builds
  multi-second standing queues: srtt median 1.7 s, session-frame p50
  latency 4.1 s.
- Offered load does not respond to loss at all: constant offered bytes
  measured at 0%, 2%, and 5% loss (retransmit ratio 1.0 → 2.3 → 5.1).

A conforming sender therefore MUST bound its aggregate re-offer rate
under congestion: exponential backoff of the per-channel retransmission
interval across consecutive unacked RTOs, and a per-connection bound on
aggregate unacked bytes in flight, reduced multiplicatively on RTO
expiry and restored additively on clean RTTs (AIMD over the existing
RTT-paced sending). This is unilateral sender policy — no wire change,
no `ver` bump. Constants are implementation-chosen (the RFC 0007
evolutionary metric-vector machinery is a candidate tuning path for
them); the measurements above, reproducible via `just debug-mux-load`,
are the regression bar. IMPLEMENTED 2026-08-05 (posh#155,
`remote/agent.rs`: per-channel exponential backoff capped at 8×, and the
AIMD bound as a per-RTO-window token bucket that engages only below its
256 KiB max — an uncongested sender is byte-identical to the pre-§9.2
one; `POSH_CONGESTION=0` is the rollback switch). Measured effect,
same harness: constrained-link retransmit ratio 10× → 3.75 with 5×
fewer queue drops and 3.4× less wire traffic; bufferbloat retx 12.25 →
1.42 with session-frame p50 4.1 s → 1.7 s; offered load now responds to
loss (constant → 25/4.8/3.2 MB across 0/2/5%). Known trades, recorded:
goodput on the constrained preset held ≈constant (the response bounds
waste, it does not raise throughput on a lossy floor), AIMD
underutilizes high-random-loss unconstrained links (80 KB/s at 5% — the
classic loss-signal trade), and deep-queue standing delay is only
bounded, not eliminated (a delay-based signal is out of §9.2's scope).
M2's mechanism gate is satisfied.

#### 9.3 Flow control

§3.4 and §4 REQUIRE hard bounds on concurrent channels, buffered bytes, and
concurrent reassemblies, enforced by refusal. Those bounds exist for the
allocation-exhaustion reason given under Security Considerations and are
REQUIRED for it.

They are not backpressure. There is no credit or window mechanism at either the
channel or the connection level, so a sender that outpaces a receiver has its
channel refused rather than slowed.

**RESOLVED 2026-08-05, by measurement (posh#144): deliberately no
credit/window mechanism, conditional on the §9.2 response.** The
§3.4/§4 hard bounds are the normative backpressure statement: the
`agent` kind's 8-channel × 32 KiB-per-instruction cumulative windows
bound per-connection in-flight to ≤256 KiB plus the pending session
frames, and the clean-path baseline confirms that bound is exactly what
clocks throughput. The measured session-frame degradation under load
(delivery 96% → 74%, p50 latency 188 ms → ~390 ms as agent bulk
saturates a constrained link at 1–8 sessions) is driven by the §9.2
uncontrolled re-offer flooding the shared bottleneck queue — sender-side
§4.1 ordering cannot help once the contention is in the network queue —
not by missing receiver credit. Re-measured 2026-08-05 with the §9.2
mechanism in place: session-frame latency under load RECOVERED — p50
254 ms at 8 sessions + full bulk (control 188 ms; 401 ms pre-mechanism)
and near-control 165 ms at 1 session, delivery 74% → 89% — so this
resolution STANDS. A future credit mechanism remains fenced behind §9.1
(a `ver` bump or new kind).

#### 9.4 Key update

Not introduced by this document, and recorded only because this document changes
its significance. posh holds one AEAD key for a connection's lifetime, with a
deterministic counter nonce; there is no nonce-reuse exposure. There is also no
rekey and no forward secrecy, which mattered less when a connection died with
its session and matters more for a connection intended to outlive every session
on it.

A future revision adding key update SHOULD carry the key phase either in a `ver`
value or on reserved channel identifier 0 (§3.1). Both are reserved by this
document partly for that purpose, so the mechanism can be added without a wire
break.

Tracked as posh#145, which is in turn gated on posh#146: while the session key
arrives from the ssh bootstrap there is nothing to rekey *with*, so a key-update
mechanism is best designed against whatever handshake replaces it.

## Security Considerations

- **Trust boundary is unchanged.** Channels ride inside the existing AEAD seal;
  a peer that can inject a channel identifier has already broken the seal.
  Nothing here weakens the datagram authentication or replay protections of RFC
  0001, and §7 preserves RFC 0008's rule that the session daemon never brokers
  SSH-agent key material.
- **Multiplexing widens what one authenticated peer can consume.** Concurrent
  channels and concurrent reassemblies are both attacker-influenceable by an
  authenticated peer. The bounds in §3.4 and §4 are REQUIRED for that reason,
  not merely for hygiene: without them a peer could force unbounded allocation
  by opening channels or by interleaving fragments across many instruction ids.
- **`agent/sock` becomes a bound socket rather than a symlink** (§7). The
  directory hardening FDR 0004 applies to `<base>/agent/` — 0700, self-owned,
  symlink-rejecting — MUST continue to apply, and an implementation MUST NOT
  adopt a pre-existing socket at that path it did not create.
- **Agent reachability outlives any one session, not every session** (§5). A
  connection with no open `session` channel MUST NOT service agent channels —
  the §5 serviceability bound — so exposure never exceeds the union of session
  lifetimes. A standing (session-less) connection is expressible only as the
  explicit opt-in FDR 0014 defines (the timed `posh agent keep`, since
  2026-12-28); an implementation MUST NOT default to one.
- **Malformed payloads are corruption, not attack surface**, since the peer is
  authenticated — but they MUST cause the instruction to be discarded, never a
  panic or an over-read. This restates the RFC 0001 §3 and RFC 0008 rule for the
  new payloads of §2 and §5.

## Conformance Testing

- Envelope encode/decode roundtrip, including a rejected `ver` and a truncated
  envelope. IMPLEMENTED:
  `remote::channel::tests::envelope_roundtrip_prefixes_nine_bytes`,
  `envelope_rejects_unknown_ver_and_truncation`, and the receive-gate
  discard-without-teardown pair
  `remote::server::tests::enveloped_receiver_discards_unknown_ver_and_stays_alive`.
- Identifier partitioning: allocation stays within a peer's own space, ordinals
  start at 1, identifier 0 is refused as a data channel, and a RESERVED kind is
  closed rather than treated as a connection error. IMPLEMENTED (partial):
  `remote::channel::tests::id_partition_roundtrips_initiator_kind_ordinal`,
  `allocator_starts_at_one_and_is_monotonic_per_kind`,
  `control_identifier_is_never_allocated_and_is_rejected_as_data`, and
  `remote::server::tests::enveloped_receiver_discards_foreign_channel` — the
  single-session increment discards a RESERVED kind without yet answering the
  SHOULD-level CLOSE.
- Concurrent reassembly (§4): interleaved fragments of two instructions both
  complete — the direct regression test for the discard-on-different-id
  behaviour this document forbids. Plus eviction under the byte bound.
  IMPLEMENTED: `remote::sync::tests::interleaved_instructions_both_complete`
  (the required inversion — not deletion — of the pre-implementation pin
  `interleaved_instructions_destroy_each_other_today`),
  `four_concurrent_assemblies_all_complete` (the §4 floor), and
  `byte_bound_evicts_least_recently_updated_assembly`.
- Agent channel (§5): OPEN/data/CLOSE lifecycle over the envelope, cumulative
  retransmission across a simulated loss, FAIL surfacing as a closed socket, and
  a payload larger than the retired 247-byte capability budget completing in one
  instruction. IMPLEMENTED: `remote::agent::tests::`
  `enveloped_agent_channel_open_data_close_lifecycle`,
  `enveloped_agent_retransmits_unacked_tail_across_loss`,
  `enveloped_agent_fail_surfaces_as_closed_socket`,
  `enveloped_agent_instruction_exceeds_retired_cap_budget`,
  `enveloped_agent_channel_bound_refused_with_fail` (the §3.4 bound), and
  `session_instructions_precede_bulk_agent_data` (the §4.1 ordering); retired
  ids verified absent by the enveloped no-retired-cap-ids tests across
  server, client, and relay encode sites.
- Ownership (§7): a second endpoint MUST NOT take over a live peer's bound
  `agent/sock` (the §8 configuration), and a single endpoint binds it directly
  with no symlink present. IMPLEMENTED (mux M1; `POSH_MUX` DEFAULT-ON since
  the 2026-08-04 FDR 0014 promotion — the per-connection election is retained
  for the `POSH_MUX=0` opt-out and mixed-version peers per this section's
  conditional rule, and M1 keeps `agent/sock` a symlink so mux and legacy
  endpoints elect as siblings; the direct bind stays a future decision gated
  on retiring the opt-out): single-client-host sole ownership is proven by
  `remote::mux::tests::agent_forward_mux_m1_two_sequential_invocations_one_owner_zero_handoff_window`
  (the deterministically named mux socket is the sole owner, zero `srv-*`
  endpoints exist, the target never moves); no-takeover-from-a-live-peer by
  `remote::agent::tests::takeover_judges_mux_link_target_by_pidfile_liveness`;
  and the §8 two-client-host election (the FDR 0014 ratified policy) by
  `remote::agent::tests::two_mux_endpoints_elect_the_most_recently_active_client_host`.
- The posh#136 regression: with one connection per client host, the handoff
  outage MUST NOT be reachable — no interval exists in which `agent/sock` is
  absent or resolves to an endpoint that cannot serve. The measuring test was
  `remote::agent::tests::handoff_between_two_endpoints_leaves_a_multi_tick_outage`;
  the posh#152 interim repoint superseded it as
  `handoff_repoints_to_the_active_sibling_on_the_inactivity_edge` (asserting
  zero stale/absent time at the edge). That interim proof is NOT this bullet's
  bar. IMPLEMENTED (mux M1; the default path since the 2026-08-04 `POSH_MUX`
  promotion):
  `remote::mux::tests::agent_forward_mux_m1_two_sequential_invocations_one_owner_zero_handoff_window`
  (`just debug-agent-e2e`) kills one of two forwarded invocations sharing the
  endpoint (ensured sequentially; the cold-start concurrent spawn race is
  pinned by `remote::mux::tests::ensure_mux_conn_concurrent_cold_start_races_to_one_daemon`)
  and asserts every real `ssh-add -l` from the instant of departure succeeds
  with the symlink target unchanged — no reachable outage interval.
- Cross-host flows (real sshd, real `ssh-agent`, roam) remain covered by `just
  debug-agent-e2e` and `docs/manual-testing.md`.

## Compatibility

- This is a **flag-day wire change** for the datagram transport, selected out of
  band per §6. Baseline peers are unaffected because a baseline server is never
  invoked with the selector; there is no mixed-mode connection.
- The `ServerFrame` and `ClientMessage` encodings are unchanged — they become the
  `session` channel's payload verbatim, so the frame codecs, the capability
  table, and the posh-proto contracts are untouched. Verified, not assumed:
  `remote::sync::tests::a_nine_byte_envelope_prefix_leaves_both_codecs_verbatim`
  decodes both message types unaltered from behind a §2 envelope. Both decoders
  take a `&[u8]`, so decoding from an offset needs no codec change.
- RFC 0001 capability ids 6/7/8 are retired, not reused (§7). A baseline peer
  that still sends them remains unambiguous.
- Migration is incremental, with two explicit gates. The first increment is the
  `agent` kind plus a single `session` channel — the complete wire change; no
  later increment touches the envelope again. Closing posh#136, however, takes
  the first increment AND the one-connection-per-client-host property, i.e. the
  #54 mux endpoint: until connections are shared, enveloped connections keep the
  FDR 0004 election (§7) and the posh#136 window persists. The §9.2/§9.3
  decisions gating additional `session` channels were RESOLVED 2026-08-05 by
  measurement (see those sections): §9.3 needs no mechanism, but §9.2 requires
  a sender-side congestion response — implemented the same day (posh#155),
  after which additional `session` channels SHIPPED behind the opt-in
  `POSH_MUX_SESSIONS` (the M2 revision of the #54 design doc): client-space
  session ordinals >= 2 carry a 1-byte micro-envelope (data/open/close, plus
  `switch` — the FDR 0012 §3.1 bridge→client retarget notice carrying the new
  `[group/]session` target, so the client updates its stored target and a
  later reconnect re-drives the OPEN with the switched session; an old peer
  skips the unknown micro-kind, so the switch still repaints and only
  reconnect-after-switch survival is lost; the §3.3 open-carries-binding rule
  made positional-safe against datagram reordering), ordinal 1 remains the
  bare single-session/heartbeat stream,
  and single-session receivers MUST ignore higher ordinals rather than feed
  them to their frame paths. The `open` micro-envelope body is the RFC 0001
  target, optionally followed by a `NUL` and a `u64 LE` **resume base**
  (posh#162): a base of 0 encodes as the bare target (byte-identical to the
  original format), and a nonzero base — carried only on a reconnect re-drive
  — tells the fresh remote endpoint to seed its frame-offset so the reattached
  session daemon's restarted frame numbering continues above the client's
  applied ceiling (else the reattach `Full` is dropped as stale and the client
  wedges). Targets never contain `NUL`, so the split is unambiguous; a
  malformed tail falls back to the bare-target reading. The gate was promoted to DEFAULT ON
  2026-09-03 (`POSH_MUX_SESSIONS=0` is the opt-out, the same off-switch
  shape as `POSH_MUX`); the wire contract is unchanged — the per-invocation
  fallback remains the behaviour on any establishment failure.
- Future channel kinds MUST use a RESERVED kind value; future envelope fields
  MUST use a `ver` bump. Neither may be added ad hoc.

## References

Normative:

- RFC 0001: posh target grammar and capability table — §3 registry amended by §7.
- RFC 0008: posh unified session frame transport — §3 and §4 amended by §7.
- [RFC 2119] Key words for use in RFCs to Indicate Requirement Levels.

Informative:

- FDR 0004: SSH agent forwarding over the posh transport — the mechanism §5
  replaces.
- FDR 0014: Stable forwarded-agent endpoint — the feature record this contract
  serves; owner of the §8 multi-client-host policy and of any future
  standing-connection opt-in relaxing the §5 serviceability bound.
- FDR 0012: Session layer collapse — the relay-retarget extension; its v1
  explicitly scopes cross-host chaining out, which is why §3.3 binds identity at
  OPEN rather than per datagram.
- posh#136: the intermittent agent-forwarding failure, and the (since zeroed
  by the posh#152 interim, pending the mux) 9.9 s handoff
  outage measured in `crates/posh/src/remote/agent.rs`.
- github #54: the phase-2 connection mux — the process model this wire contract
  enables, closed as a decision without an implementation.
- github #103: host-global agent rendezvous — out of scope here; §8 is the
  nearest boundary.
- posh#142, posh#145: the §9.1 / §9.4 deferred mechanisms. posh#143 and
  posh#144 (§9.2 / §9.3) were RESOLVED 2026-08-05 by the `remote/loadprobe.rs`
  measurements; the §9.2 sender-side congestion response is tracked as its own
  implementation issue and gates M2.
- posh#146: a 0-RTT handshake fastpath — not a concern of this document, but
  the prerequisite for §9.4's key update.
