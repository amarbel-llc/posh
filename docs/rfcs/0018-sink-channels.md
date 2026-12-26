---
status: proposed
date: 2026-12-24
---

# posh Sink Channels (`sink` kind, `SINK`)

## Abstract

This document proposes a fourth channel kind for the RFC 0011 envelope:
`sink` (kind 3), by which a program on the **server** host asks the
**client** host to read from, or write to, a named endpoint on the client's
side. One endpoint is built in, `pasteboard` (FDR 0024); others are named by
a URI scheme the client lists (§10, FDR 0025). One channel carries one
request and its answer. The document specifies the open body, the exchange,
the refusal reasons, the limits, the capability entry (`SINK`) by which the
server learns that the client serves the kind, and the two local messages by
which the mux endpoint hands a request to a viewport. It is the wire contract
behind FDR 0024. **Nothing in it is implemented** (posh#269 is design only);
the identifiers it names are proposed, not allocated.

## Introduction

FDR 0024 explains the feature and why it is a channel and not OSC 52 or a
frame extra. The shape is the forwarded agent's, mirrored:

- like `agent`, the **server** opens the channel, because the request starts
  on the remote host and exposes something of the client's;
- like `forward`, the payload is a flow-controlled byte stream with a
  half-close and a parameter block on open.

So this document defines no new stream mechanism. It reuses RFC 0017's
payload, reliability, flow control, half-close and close rules by reference,
and adds only what differs: who opens, what the open body says, and what the
two byte streams mean.

Scope. The client-side policy (the prompt, grants, timeouts) is FDR 0024's.
This document fixes what crosses the wire so that the policy can be enforced
on the client alone.

## Requirements Language

The key words "MUST", "MUST NOT", "REQUIRED", "SHALL", "SHALL NOT", "SHOULD",
"SHOULD NOT", "RECOMMENDED", "MAY", and "OPTIONAL" in this document are to be
interpreted as described in RFC 2119.

## Specification

### 1. The kind

RFC 0011 §3.2's table would gain one row:

| Kind | Name | Payload | Initiator |
|---|---|---|---|
| 3 | `sink` | sink-channel payload (§2) | server |

- One `sink` channel carries one request and its answer.
- Client-initiated identifiers of kind 3 are RESERVED. A receiver of this
  revision MUST discard an instruction on one.
- A peer that does not implement this document discards kind 3 as a RESERVED
  kind (RFC 0011 §3.2). A server therefore MUST NOT open a `sink` channel
  unless the client advertised `SINK` (§7).

The number 3 and the capability id of §7 are the next free values on
2026-12-24. The implementing change takes the next free values at that time
and edits RFC 0011 §3.2 and RFC 0001 §3 in place.

### 2. The payload

The payload is RFC 0017 §2's, byte for byte: `flags`, `send_base`,
`recv_ack`, `window`, an open body when OPEN is set, then data. RFC 0017
§4 (the stream), §5 (closing) and its flag bits (OPEN, CLOSE, FAIL, EOF,
PING) apply unchanged, with "TCP socket" read as "the request's buffer".
Only the open body (§3) and the meaning of FAIL's reason (§5) differ.

### 3. The open body

Present if and only if OPEN is set:

    +--------+---------+----------------+--------------+----------+
    | op: u8 | type:u8 | length: u32 LE | n_fields: u8 | fields…  |
    +--------+---------+----------------+--------------+----------+

    field := | key: u8 | len: u8 | value: len bytes (UTF-8) |

- `op`: `1` = WRITE (the server sends content to the endpoint), `2` = READ
  (the server asks for the endpoint's content). Any other value MUST be
  answered with FAIL `unsupported`.
- `type`: the content type. `1` = plain text, UTF-8. Other values are
  RESERVED (images and other pasteboard types would be added here). An
  unknown type MUST be answered with FAIL `unsupported`.
- `length`: for WRITE, the exact number of content bytes the server will
  send. For READ, the largest number of bytes the server will accept. A
  client MUST answer a WRITE whose `length` is above its limit (§6) with
  FAIL `too-large` before buffering any content.
- `fields`: at most 8, each value at most 255 bytes. Keys:

  | Key | Name | Meaning |
  |---|---|---|
  | 1 | `endpoint` | REQUIRED. The endpoint's name: `pasteboard`, or an address of the form `scheme:rest` (§10). An unknown name or scheme MUST be answered with FAIL `unsupported`. |
  | 2 | `session` | The session the caller says it runs in (`$POSH_SESSION`), if any. |
  | 3 | `program` | The caller's program name as the server host reports it. |
  | 4 | `label` | A short note from the caller. |

  A receiver MUST ignore a key it does not know. Keys 2 to 4 are **claims of
  the server host**. A client MUST NOT use them for an access decision and
  MUST present them to the user as claims.

### 4. The exchange

**WRITE.** The server sends OPEN, then `length` bytes of content, then EOF.
The client MUST NOT act on, or ask the user about, content it has not
received in full: what the user is shown is what is written. After its
decision the client sends either

- one status byte `0x00` (done) followed by EOF, once the endpoint has
  accepted the content, or
- FAIL with a reason (§5).

**READ.** The server sends OPEN and EOF, with no content. After its decision
the client sends either

- the content, at most `length` bytes, followed by EOF, or
- FAIL with a reason (§5).

In both cases:

- The client MUST NOT send any content, and MUST NOT touch the endpoint,
  before its policy has admitted the request.
- A retransmitted OPEN is the same request (RFC 0011 §3.3). A client MUST NOT
  ask the user twice for one channel.
- If the server's caller goes away, the server sends CLOSE. The client MUST
  then withdraw the request from the user, and MUST NOT touch the endpoint
  for it afterwards.
- A channel does not survive a rebuilt transport (RFC 0017 §8). The client
  MUST withdraw every pending request of a connection it tears down.

### 5. Refusal reasons

A FAIL's reason is UTF-8, at most 255 bytes (RFC 0017 §2), of the form
`code: text`. The `code` is one word from this closed set; `text` is for a
person.

| Code | Meaning |
|---|---|
| `denied` | The user refused this request. |
| `timeout` | Nobody answered in time. |
| `muted` | The user asked not to be asked again from this server. |
| `busy` | Too many requests are waiting (§6). |
| `no-viewport` | No client is attached that could ask the user. |
| `off` | The client does not serve this endpoint or this `op`. |
| `too-large` | The content is above the limit. |
| `unsupported` | Unknown `op`, `type` or `endpoint`. |
| `empty` | READ: the endpoint holds nothing of the asked type. |
| `failed` | The endpoint could not be read or written; `text` says why. |

A receiver MUST treat an unknown code as `failed`. A client MAY collapse
`denied`, `timeout` and `muted` into `denied`; the operator ruled that posh's
own client sends the distinct codes (FDR 0024 Q7, 2026-12-26).

### 6. Limits

- A client MUST bound the content of one request. 1 MiB is RECOMMENDED.
- A client MUST bound the requests waiting for the user per connection and
  MUST answer an OPEN past the bound with FAIL `busy`. 4 is RECOMMENDED.
- A client MUST bound concurrent `sink` channels per connection (RFC 0011
  §3.4). 8 is RECOMMENDED.
- A client SHOULD refuse new requests from a server for a short time after
  the user denied one (10 s is RECOMMENDED), answering `busy`.

### 7. Negotiation: `SINK`

RFC 0001's capability registry would gain:

| ID | Name | Sent by | Payload | Meaning |
|---|---|---|---|---|
| 26 | `SINK` | both | client: ≥ 2 bytes; server: 1 byte | Client entry: a version byte (`1`), then one byte of `op` bits the client serves (`0x01` WRITE, `0x02` READ) for the `pasteboard` endpoint, then OPTIONALLY the scheme list of §10; a reader ignores bytes after what it knows. Server entry: the version byte it will speak. |

- A client that serves the kind sends its entry wherever it sends the
  `SERVER_IDENT` request (RFC 0013 §3). A server that implements this
  document answers with its entry on the frame that carries its identity.
- A server MUST NOT create its socket for callers, and MUST NOT open `sink`
  channels, on a connection whose client sent no `SINK` entry. A caller
  finds no socket, and the tool reports from that alone that the connection
  does not offer the feature.
- A server MUST NOT open a channel for an `op` the client's entry does not
  list; it refuses its caller with `off` itself.
- A client that receives no server entry knows the server will never open
  one. Nothing else changes for it.
- A server MAY be configured not to serve (an operator setting). It then
  sends no entry and creates no socket.

### 8. Sessions and serviceability

- **A `sink` channel is serviceable only while the client has a viewport**
  that can ask the user. This is the equivalent of RFC 0011 §5's bound for
  `agent`: exposure is held to the time a person can see the request. A
  connection kept alive only by forwards (FDR 0023's holds) MUST answer every
  OPEN with FAIL `no-viewport`.
- A `sink` channel is not bound to a `session` channel. The `session` field
  of §3 is a hint for choosing which viewport asks.

### 9. Local messages: endpoint to viewport

The mux endpoint (the local daemon that owns the connection) does not own a
terminal. It hands a request to one viewport over the local socket that
viewport already holds (`MuxTag`, `remote/mux.rs`). Two tags would be added:

| Tag | Direction | Body |
|---|---|---|
| `SinkAsk` | endpoint → viewport | request id (`u64`), `op`, `type`, the §3 fields, the server's identity string, and for WRITE the content |
| `SinkAnswer` | viewport → endpoint | request id, a §5 code or `ok`, the reason text, and for a granted READ the content |

- The endpoint MUST send a request to exactly one viewport and MUST apply the
  first `SinkAnswer` for its id; later ones are ignored.
- The endpoint sends `SinkAsk` with a body that holds only the request id to
  withdraw that request (§4).
- A viewport that does not know the tags is an older build; the endpoint
  MUST NOT count it as able to ask. (The hello exchange of the local socket
  carries the build; the implementing change says how it is read.)
- If the viewport's socket closes before it answered, the endpoint answers
  the channel with FAIL `no-viewport`.

These messages never leave the client host. They are specified here because
a viewport and an endpoint of different builds meet on one machine
(`just debug-posh-builds`).

### 10. Named endpoints

FDR 0025 extends the kind from the pasteboard to endpoints named by an
address. Nothing in §2, §4, §5, §6, §8 or §9 changes.

- An address is `scheme:rest`. `scheme` is 1 to 16 bytes of `a-z`, `0-9` and
  `-`, starting with a letter. `rest` is UTF-8 with no control characters.
  The whole address is at most 255 bytes (the field limit of §3).
  `pasteboard:` and the bare name `pasteboard` are the same endpoint.
- A client interprets only the scheme. What `rest` means belongs to whatever
  serves that scheme on the client's host.
- **The scheme list.** A client that serves named endpoints appends to its
  `SINK` entry, after the two bytes of §7:

      | n: u8 | n × ( len: u8 | scheme: len bytes | ops: u8 ) |

  `ops` uses §7's bits. A client that serves none appends nothing; a missing
  list and `n = 0` mean the same.
- A server MUST NOT open a channel for a scheme the list does not hold, or
  for an `op` its entry does not carry; it refuses its caller with `off`
  itself.
- **Looking before asking.** To show the user what an address names, a client
  MAY look the address up before its policy has admitted the request. This
  is the one exception to §4's "MUST NOT touch the endpoint", and it is
  bounded: the lookup MUST NOT change the endpoint, and nothing learned from
  it (not that the address exists, not a size, not an error) may reach the
  server before admission. A failed lookup MUST be answered with a code the
  server cannot tell from a user's refusal.
- After admission, an endpoint that refuses or fails is answered with FAIL
  `failed`.
- The limits of §6 apply per connection across all endpoints together.

## Security Considerations

- **The trust boundary is RFC 0011's.** Channels ride inside the AEAD seal.
- **The server is the untrusted party for this kind.** Everything in the open
  body is its claim. The client decides alone, and every REQUIRED check of
  §4, §6 and §8 is on the client.
- **The client never volunteers content.** A READ's content is sent only
  after admission; a refused READ reveals no content and no size. The `empty`
  and `failed` codes reveal that the endpoint was looked at, so a client MUST
  NOT send them before admission either.
- **`denied` versus `timeout`** tells the server whether a person was
  present. §5 lets a client hide that.
- **Bounds are REQUIRED** so that an authenticated but hostile server cannot
  force unbounded allocation or an unbounded queue of questions (§6).
- **Malformed payloads** (a short open body, a field that overruns, text that
  is not UTF-8 for `type` 1) MUST be answered with FAIL or discarded, never a
  panic or an over-read.
- **Content is not logged** by a conforming implementation: logs carry sizes,
  codes and the claimed fields.

## Conformance Testing

NOT IMPLEMENTED. The implementing change is expected to supply, in the style
of RFC 0017's list: the open-body codec round trip and its malformed cases;
WRITE and READ end to end over the production endpoint and peer loops with a
scripted viewport; each §5 code; the §6 bounds; a retransmitted OPEN asking
once; a withdrawn request on CLOSE and on a rebuilt wire; a client without
`SINK`; and a viewport too old to know `SinkAsk`.

## Compatibility

- Additive, on the path RFC 0011 lays down for new kinds: no `ver` bump.
- An older client discards kind 3; §7 keeps a server from opening any. An
  older server never opens one and ignores the client's entry.
- `type`, the field keys, the `op` bits of the capability payload and the
  capability's version byte are the extension points.
- Named endpoints (§10, FDR 0025) use them and nothing else: an appended
  scheme list in the capability payload, and addresses in the existing
  `endpoint` field. A client that knows only the pasteboard sends no list and
  answers any other name with `unsupported`; a server that knows only the
  pasteboard ignores the list's bytes and never sends another name. No new
  capability id and no version bump.

## References

Normative:

- RFC 0011: posh multiplexed datagram channels.
- RFC 0017: posh TCP forward channels (the payload and stream rules reused).
- RFC 0001: capability table. RFC 0013 §3, RFC 0014 §1: the identity
  exchanges §7 rides on.
- [RFC 2119] Key words for use in RFCs to Indicate Requirement Levels.

Informative:

- FDR 0024: the remote pasteboard tool, the feature this contract serves.
- FDR 0025: named sinks and sources, which §10 serves.
- FDR 0004, FDR 0014: agent forwarding, the server-initiated precedent.
- posh#269: the request.
