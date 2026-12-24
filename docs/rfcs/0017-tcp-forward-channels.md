---
status: experimental
date: 2026-12-24
---

# posh TCP Forward Channels (`forward` kind, `TCP_FORWARD`)

## Abstract

This document adds a third channel kind to the RFC 0011 envelope: `forward`
(kind 2), a reliable, flow-controlled byte stream that carries one TCP
connection between the two hosts of a posh connection. It specifies the
channel's payload (cumulative offsets, a receive window, a half-close marker
and the target a channel is opened to), its lifecycle, its limits, and the
capability entry (`TCP_FORWARD`, RFC 0001 id 25) by which a client learns that
the far end serves the kind. It is the wire contract behind FDR 0023 (local
port forwarding, the equivalent of `ssh -L`). It changes nothing in the
`session` and `agent` kinds.

## Introduction

RFC 0011 gave the transport more than one stream and defined two kinds:
`session` (a state synchronization) and `agent` (a byte stream sized for SSH
agent messages). A forwarded TCP connection is also a byte stream, so the
obvious move is to carry it on the `agent` payload. That payload cannot carry
it, for three reasons that are all visible in RFC 0011 itself:

- **No flow control.** RFC 0011 §9.3 resolved, by measurement, that the
  `agent` kind needs no credit or window, because its traffic is bounded by
  the size of agent messages. A TCP connection has no such bound: a download
  into a slow reader would grow the receiver's buffer without limit, or (as
  the `agent` implementation does on a full socket) drop the connection.
- **No half-close.** An agent connection ends when either side closes. A TCP
  client may shut down its sending half and still read the reply; closing the
  channel at that moment loses the reply.
- **No target.** An `agent` OPEN carries no parameters, because there is one
  agent. A forward names a host and a port.

RFC 0011 §9.1 and §9.3 both fence exactly this: a mechanism for stream-shaped
traffic is to be defined "behind a `ver` bump or a new kind rather than
redefining §5's payload in place". This document takes the new kind. The
`agent` payload stays byte-identical.

Scope. This document specifies the `forward` kind for connections the
**client** opens (local forwarding). It reserves, and does not specify, the
server-initiated half of the identifier space (remote forwarding, `ssh -R`).
Who listens, where, and what the user types are FDR 0023's.

## Requirements Language

The key words "MUST", "MUST NOT", "REQUIRED", "SHALL", "SHALL NOT", "SHOULD",
"SHOULD NOT", "RECOMMENDED", "MAY", and "OPTIONAL" in this document are to be
interpreted as described in RFC 2119.

## Specification

### 1. The kind

RFC 0011 §3.2's table gains one row:

| Kind | Name | Payload | Initiator |
|---|---|---|---|
| 2 | `forward` | forward-channel payload (§2) | client |

- One `forward` channel carries one TCP connection. The client opens the
  channel when it accepts a connection on a forwarding listener; the server
  connects to the target named by the OPEN (§3).
- Server-initiated identifiers of kind 2 are RESERVED for remote forwarding.
  A receiver of this revision MUST discard an instruction on one, as RFC 0011
  §3.2 requires for any identifier it does not admit.
- A peer that does not implement this document discards kind 2 as a RESERVED
  kind and sends nothing back. A client therefore MUST NOT open a `forward`
  channel unless the server advertised `TCP_FORWARD` (§7).

### 2. The payload

    +----------+------------------+------------------+----------------+------------+-------+
    | flags:u8 | send_base:u64 LE | recv_ack: u64 LE | window: u32 LE | [open body]| data  |
    +----------+------------------+------------------+----------------+------------+-------+
    0          1                  9                  17               21

- `flags` bits:

  | Bit | Name | Meaning |
  |---|---|---|
  | `0x01` | OPEN | The sender opened this channel and has not yet seen an instruction from the peer on it. An open body follows the header (§3). |
  | `0x02` | CLOSE | Terminal: the channel is over. See §5. |
  | `0x04` | FAIL | Terminal: the far end could not serve the connection. `data` is a UTF-8 reason of at most 255 bytes, not stream bytes. |
  | `0x08` | EOF | The sender's stream ends at `send_base + len(data)` (§4.3). |
  | `0x10` | PING | The receiver MUST answer with one instruction promptly (§4.2). |

  The remaining bits are RESERVED and MUST be zero. A receiver MUST ignore an
  instruction with an unknown bit set.
- `send_base` is the offset of the first byte of `data` in the sender's
  cumulative stream on this channel.
- `recv_ack` cumulatively acknowledges the peer's stream: every offset below
  it has been accepted. An accepted EOF counts as one offset (§4.3).
- `window` is the number of stream bytes at and above `recv_ack` that the
  sender of this instruction is prepared to accept (§4.2).
- The header is 21 bytes. A shorter payload MUST be discarded.

### 3. Opening a channel

The open body is present if and only if OPEN is set:

    +--------------+--------------+------------------+
    | port: u16 LE | host_len: u8 | host: host_len B |
    +--------------+--------------+------------------+

- `host` is the target as the user wrote it: a DNS name, an IPv4 literal or
  an IPv6 literal without brackets, UTF-8, 1 to 255 bytes. `port` MUST NOT be
  zero. A receiver MUST answer a malformed open body with FAIL.
- RFC 0011 §3.3 applies unchanged: the channel opens implicitly on the first
  instruction, the opener sets OPEN on every instruction until it receives one
  from the peer on the identifier, and a duplicate OPEN is a retransmission.
  Because OPEN repeats, the open body repeats with it; `data` follows the open
  body.
- The server resolves and connects to the target itself. The client's stream
  MAY carry data before the connect finishes; the server buffers it within its
  window.
- The server MUST answer a target it cannot reach (resolution failure,
  refusal, timeout), a refused target (§6) and an exhausted limit (§6) with
  FAIL and a reason. A FAIL affects that channel only.

### 4. The stream

#### 4.1 Reliability

- Each direction is a cumulative byte stream. A receiver MUST deliver bytes to
  its TCP socket in offset order and MUST NOT deliver a byte twice.
- A receiver MUST discard data whose `send_base` is above its next expected
  offset (a gap); it SHOULD then send one instruction promptly, so the sender
  learns the receiver's position without waiting for a timer.
- A sender MUST retransmit unacknowledged bytes. It MAY have several
  instructions in flight ahead of the acknowledgement (within §4.2 and §4.4);
  on a retransmission timeout it MUST resume from the acknowledged offset.
- A sender SHOULD bound the data of one instruction so that the loss of a
  single datagram costs little: the fragments of an instruction are delivered
  all or nothing (RFC 0011 §1). 8 KiB is RECOMMENDED.
- `recv_ack` MUST only be read cumulatively (RFC 0011 §9.1 stands).

#### 4.2 Flow control

- A sender MUST NOT send stream bytes at offsets at or above
  `recv_ack + window`, using the most recent `recv_ack` and `window` it has
  received from the peer (of two instructions, the one with the higher
  `recv_ack` is the more recent; on a tie, the one received later).
- Until it has received an instruction from the peer on the channel, a
  sender MUST assume a window of 16 KiB. A receiver therefore MUST be able to
  buffer at least that much per channel from the moment the channel opens.
  This is what lets a request ride with the OPEN instead of waiting a round
  trip for the first window.
- A receiver MUST advertise a window no larger than the space it actually has
  for bytes it has accepted and not yet written to its socket. It MAY discard
  bytes beyond the window it advertised.
- A receiver whose window has grown substantially over what it last
  advertised SHOULD send an instruction promptly, and SHOULD NOT send one
  for every small read (a quarter of its buffer is the implemented
  threshold).
- A sender that has data pending and cannot send any of it because of the
  window MUST send an instruction with PING set, and no data, on its
  retransmission cadence, until the window opens. This is the window probe: it
  covers the loss of the instruction that reopened the window.
- A receiver of PING MUST send one instruction promptly. PING itself carries
  no state and is not acknowledged.
- An endpoint MUST stop reading its TCP socket while its unacknowledged
  outbound buffer for the channel is at its bound, so that the pressure
  reaches the local TCP peer instead of the endpoint's memory.

#### 4.3 Half-close

- When an endpoint's TCP socket reports end of input, it sets EOF on every
  instruction that reaches the end of its stream, that is, whose
  `send_base + len(data)` is the stream's final offset `E`.
- The EOF occupies offset `E`: a receiver that has accepted every byte below
  `E` and sees EOF accepts it and acknowledges `E + 1`. It MUST NOT accept an
  EOF while bytes below `E` are missing. EOF does not consume window.
- A receiver that accepted an EOF MUST shut down the sending half of its TCP
  socket once every accepted byte has been written to it, and MUST keep
  carrying the other direction.
- The sender retransmits the EOF-bearing instruction until `recv_ack` is
  `E + 1`.

#### 4.4 Congestion

The sender obligations of RFC 0011 §9.2 apply to `forward` data: exponential
backoff of the retransmission interval across consecutive unacknowledged
timeouts, and a bound on unacknowledged bytes in flight that is reduced
multiplicatively on a retransmission timeout and restored additively on
progress. An implementation MAY keep this state per kind rather than per
connection. RFC 0011 §4.1 applies as well: a sender with a `session`
instruction pending SHOULD send it before `forward` data, and SHOULD bound the
`forward` data it sends between two opportunities to send a `session`
instruction.

### 5. Closing a channel

- **Orderly.** A channel is finished at an endpoint when its own EOF has been
  acknowledged and it has accepted the peer's EOF. The endpoint then closes
  its TCP socket and retires the identifier. No CLOSE is sent.
- **Abort.** An endpoint that must give up a connection (a socket error, a
  reset, the listener going away, a limit) sends CLOSE. A receiver of CLOSE
  MUST close its TCP socket and discard what it has buffered for the channel.
- CLOSE and FAIL are terminal: a receiver MUST discard later instructions on
  the identifier.
- A terminal has no acknowledgement field, so it is confirmed by an answer:
  an endpoint that receives CLOSE or FAIL on a channel it still holds MUST
  send one CLOSE back. The sender of a terminal MUST retransmit it, on its
  backed-off retransmission cadence, until it receives a terminal on the
  identifier, and MAY give up after a bounded number of attempts (the peer
  may never have seen the channel). Without this, a terminal lost during an
  outage would leave the far half of an idle connection open for the life of
  the peer.
- A retired identifier is remembered (RFC 0011 §3.3). An endpoint that
  receives a non-terminal instruction on a retired identifier MUST answer it
  with CLOSE carrying its final `send_base` and `recv_ack`. This is what ends
  the exchange when the last acknowledgement of an orderly close was lost:
  the peer, still retransmitting its EOF, receives a CLOSE whose `recv_ack`
  covers that EOF, and is done.
- A CLOSE that arrives while the receiver still holds undelivered or
  unacknowledged bytes is an abort, and the receiver SHOULD reset its TCP
  socket rather than close it cleanly, so that the local peer does not take a
  truncated stream for a complete one.

### 6. Limits and refusal

- An implementation MUST bound the number of concurrent `forward` channels
  per connection and MUST answer an OPEN past the bound with FAIL (RFC 0011
  §3.4). 64 is RECOMMENDED.
- An implementation MUST bound the bytes it buffers per channel in each
  direction; the window of §4.2 is how the bound is kept. The product of the
  two bounds is the bound on total buffered bytes that RFC 0011 §3.4 requires.
- A server MAY refuse to serve `forward` channels at all (an operator
  setting). It then MUST NOT advertise `TCP_FORWARD` (§7) and MUST answer
  every OPEN with FAIL.

### 7. Negotiation: `TCP_FORWARD`

RFC 0001's capability registry gains:

| ID | Name | Sent by | Payload | Meaning |
|---|---|---|---|---|
| 25 | `TCP_FORWARD` | both | client: empty; server: 1 byte | Client entry asks whether the server serves `forward` channels. Server entry answers that it does; the byte is the version of this document's payload (`1`). |

- A client that may open `forward` channels sends the entry wherever it sends
  the `SERVER_IDENT` request (RFC 0013 §3), and the server attaches its answer
  to the same frame that carries its identity. A client thus knows, from the
  one frame that tells it what build the far end is, whether the far end
  serves the kind.
- A server that does not implement this document ignores the entry (an
  unknown id) and answers with its identity alone. A client that holds the
  server's identity and no `TCP_FORWARD` answer MUST treat forwarding as
  unsupported, MUST NOT open `forward` channels, and SHOULD say so to the
  user, naming the server's build.
- A version byte the client does not know MUST be treated as unsupported.

### 8. Sessions, agents and the rebuilt transport

- **A `forward` channel does not need a `session` channel.** RFC 0011 §5 binds
  `agent` channels to the lifetime of sessions because the agent is the
  client's authority exposed to the server. A `forward` channel is opened by
  the client, toward a target the client names; the server cannot open one
  and gains no authority from one. A connection that carries only `forward`
  channels is therefore conforming. Such a connection MUST still not service
  `agent` channels: RFC 0011 §5's bound is unchanged.
- **A `forward` channel does not survive a rebuilt transport.** When the
  connection is re-established against a fresh server process, every open
  channel is gone: the far TCP connection died with the old server. An
  endpoint MUST close the local TCP sockets of the channels it held, and new
  channels start from ordinal 1 on the new connection. Nothing is carried on
  the RFC 0015 resume cursor. Roaming is not a rebuild: the connection, and
  every channel on it, survives a change of the client's address (RFC 0011
  §3.3).

## Security Considerations

- **The trust boundary is RFC 0011's.** Channels ride inside the AEAD seal;
  a peer that can inject a `forward` instruction has broken the seal.
- **The server connects where the client says.** The client is the
  authenticated user who bootstrapped the server over ssh and can already run
  any command as that user on the server host, so a connection from the
  server host to a target of the client's choosing adds no authority the
  client did not have. It does make such connections less visible than a
  shell command would be, which is why §6 lets a server host refuse the kind.
- **The server gains nothing.** Only the client opens `forward` channels in
  this revision. A compromised server can refuse or corrupt forwarded
  streams, as it can any traffic it terminates; it cannot use the kind to
  reach into the client's host or network.
- **Listening is not on the wire.** Which local address the client listens on
  decides who can reach the server host's services through the forward. That
  choice is the client's alone and is FDR 0023's; nothing in this document
  lets a server influence it.
- **Bounds are REQUIRED for the reason RFC 0011 gives:** an authenticated peer
  must not be able to force unbounded allocation by opening channels or by
  sending into a closed window. §6 and §4.2 are those bounds.
- **Malformed payloads** (a short header, a bad open body, an unknown flag)
  MUST cause the instruction to be discarded or the channel to be FAILed,
  never a panic or an over-read.

## Conformance Testing

IMPLEMENTED. The engine tests run in virtual time with no socket
(`remote::forward::tests::`); the end-to-end tests run the production
endpoint loop and the production remote peer loop over loopback UDP with TCP
on both sides (`remote::mux::forward_e2e::`).

- Payload encode/decode round trip, including the open body, a truncated
  header, a truncated open body and an unknown flag:
  `payload_roundtrips_with_and_without_an_open_body`,
  `payload_rejects_a_short_header_and_a_bad_open_body`,
  `malformed_and_unknown_instructions_are_discarded_or_failed_never_adopted`.
- OPEN, data in both directions, EOF from each side, and the orderly close
  with no CLOSE on the wire:
  `open_carries_the_target_and_data_flows_both_ways_to_an_orderly_close`.
- The lost final acknowledgement (§5):
  `a_retired_identifier_answers_a_retransmitted_eof_with_close`.
- Retransmission across loss, reordering and duplication with the delivered
  stream byte-identical to the sent one:
  `megabytes_survive_loss_duplication_and_reordering_byte_for_byte` (engine,
  three seeds) and
  `megabytes_cross_both_ways_under_loss_while_the_terminal_stays_responsive`
  (end to end, 2% datagram loss; it also measures a keystroke's
  acknowledgement on a session channel of the same connection during the
  transfer, the §4.4 / RFC 0011 §4.1 ordering).
- The window (§4.2):
  `a_reader_that_stops_holds_the_sender_at_the_window_and_memory_stays_bounded`,
  `the_window_probe_recovers_a_lost_reopening`.
- Congestion (§4.4): `a_timeout_cuts_the_in_flight_bound_and_progress_restores_it`,
  `a_drain_is_capped_so_session_traffic_is_never_far_behind`.
- FAIL for an unreachable target, with its reason, leaving other channels
  untouched; FAIL at the channel bound and from a refusing server (§6):
  `a_failed_target_fails_that_channel_only_and_carries_the_reason`,
  `the_channel_bound_and_a_disabled_server_answer_fail`, and end to end
  `a_dead_remote_port_fails_that_connection_only_and_says_why`. Abort:
  `an_abort_reaches_the_peer_as_a_reasonless_close`, and a terminal lost in
  an outage: `a_close_lost_in_an_outage_is_retransmitted_until_the_peer_answers`.
- Negotiation (§7): against a server without `TCP_FORWARD` the client
  refuses the request, naming the build, listens on nothing and so opens no
  channel: `a_remote_that_does_not_serve_forwarding_is_reported_by_its_build`.
  (The test reads the client's side; it does not inspect the server's log.)
- Roaming and rebuild (§8):
  `a_forward_survives_the_client_changing_address_mid_connection`,
  `the_listener_survives_a_rebuilt_wire_and_a_new_connection_works`.

Not covered by an automated test: a real ssh bootstrap, a real second host
and a real network change. `docs/manual-testing.md` §7 is that walkthrough.

## Compatibility

- Additive. The envelope (`ver` 1), the `session` kind and the `agent` kind
  are unchanged, so no `ver` bump and no flag day: this is the "future
  channel kinds MUST use a RESERVED kind value" path RFC 0011 lays down.
- An older server discards kind 2 and stays silent; §7 is what keeps a client
  from sending it any. An older client never asks and never opens.
- Kind 2's server-initiated identifiers and flag bits `0x20`..`0x80` are
  reserved for later revisions (remote forwarding; selective acknowledgement,
  RFC 0011 §9.1).

## References

Normative:

- RFC 0011: posh multiplexed datagram channels — §3.2's kind table gains kind
  2; §3.3, §3.4, §4.1 and §9.2 apply to it as cited above.
- RFC 0001: posh target grammar and capability table — §3's registry gains
  id 25.
- RFC 0013: server introspection capabilities — §3's identity exchange is the
  vehicle of §7.
- [RFC 2119] Key words for use in RFCs to Indicate Requirement Levels.

Informative:

- FDR 0023: local TCP port forwarding — the feature this contract serves.
- FDR 0004, FDR 0014: SSH agent forwarding — the `agent` kind this document
  deliberately leaves alone.
- RFC 0015: session resume cursor — what a durable stream would need, and why
  a `forward` channel is not one (§8).
- posh#264: the request.
