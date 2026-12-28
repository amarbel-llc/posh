---
status: experimental
date: 2026-12-24
promotion-criteria: "`experimental` since the commit that landed the first
  working version (posh#264): the engine and end-to-end tests listed under
  Testing pass. NOT yet exercised: a real ssh bootstrap to a second host, and
  a real network change. To `stable`: that manual walkthrough done, a week of
  daily use forwarding a dev server while roaming with no forward-specific
  wedge, and the notices of a session-mode invocation reaching the viewport
  (see Limitations)."
---

# Local TCP port forwarding (`-L`, `-N`)

## Problem Statement

A web page served on a host's loopback (a dev server on two ports, say) has to
stay reachable from the browser on the machine the user is sitting at. Today
that takes `ssh -N -L 5173:127.0.0.1:5173 -L 8790:127.0.0.1:8790 user@host`
beside posh, and the ssh tunnel is a TCP connection: it dies when the network
changes or the laptop sleeps, which is exactly when posh's own session carries
on. posh should carry the forward on its roaming connection, so the page
survives what the terminal survives.

User story: *as the operator I forward local TCP ports to a host through
posh, as `ssh -N -L … user@host` does today, so that a web page served on the
host's loopback stays reachable from my browser while I roam, without a
separate ssh tunnel that dies when the network changes.*

## Interface

Two global options, before the target, in OpenSSH's spelling:

| Option | Effect |
|---|---|
| `-L [bind_address:]port:host:hostport` | Listen on `port` on this machine and carry every connection to `host:hostport`, connected **from the remote host**. Repeatable. |
| `-N` | No terminal session: set up the forwards and stay in the foreground until interrupted. Needs at least one `-L`, and a host (not a `host:session`) as the target. |

The grammar of the `-L` value is OpenSSH's. `host` may be a name, an IPv4
address or a bracketed IPv6 address (`[::1]`); so may `bind_address`.

- **Where it listens.** With no `bind_address`: `127.0.0.1` only. `localhost`
  means the same. An explicit address listens there; an empty one or `*`
  listens on every address (`0.0.0.0`). Listening beyond loopback happens only
  when the user writes it.
- **Where it connects.** From the remote host, to `host:hostport` as the
  remote host resolves it. `127.0.0.1` there is the remote host's loopback.

The forwards live exactly as long as the invocation that asked for them:
until `-N` is interrupted, or until the session's viewport ends (detach
included). They are then closed, and so is every connection through them.

## Examples

The operator's case: two ports, no terminal, survives roaming.

    $ posh -N -L 5173:127.0.0.1:5173 -L 8790:127.0.0.1:8790 user@box
    posh: forwarding 127.0.0.1:5173 -> 127.0.0.1:5173 on user@box
    posh: forwarding 127.0.0.1:8790 -> 127.0.0.1:8790 on user@box
    ^C

The same forwards for the life of a session's viewport:

    $ posh -L 5173:127.0.0.1:5173 box:dev

A local port that is taken. Nothing is forwarded, and posh says so:

    $ posh -N -L 5173:127.0.0.1:5173 -L 8790:127.0.0.1:8790 box
    posh: cannot listen on 127.0.0.1:8790: Address already in use (os error 98)
    posh: no forwards were set up (asked for 5173, 8790)

A remote port nobody listens on. That one connection is closed; the other
forward, and any session, carry on:

    posh: forward 127.0.0.1:8790: the remote host says: could not connect to 127.0.0.1:8790: Connection refused (os error 111)

A server that is too old, or whose host turned forwarding off:

    posh: the remote host runs posh 0.4.3+abc1234, which does not offer TCP forwarding (it predates posh#264, or POSH_TCP_FORWARD=0 is set there)
    posh: no forwards were set up (asked for 5173, 8790)

## How it is carried

    browser ──TCP──▶ 127.0.0.1:5173                         127.0.0.1:5173 ◀──TCP── dev server
                     │ listener                                           ▲ connect
                     ▼                                                    │
              mux endpoint (local daemon,  ══ one roaming UDP ══▶  posh-server mux
              one per destination)             connection          (remote peer)
                     ▲                    forward channel per
              posh -N -L … box            TCP connection
              (holds the forwards)        (RFC 0017)

- The **per-destination mux endpoint** (FDR 0014, `remote/mux.rs`) already
  owns the one roaming connection to a host, reconnects it when the far end
  is lost, and carries agent channels and session channels on it. Forwards go
  there too. The invocation asks the endpoint, over its local socket, to
  listen; the endpoint owns the TCP listeners and, for each accepted
  connection, opens a `forward` channel (RFC 0017). The remote peer connects
  to the target and the two ends pump bytes.
- **Roaming** is the connection's: a change of the client's address moves
  every channel with it, open TCP connections included. The server learns
  the new address from the client's next datagram. A connection that is only
  downloading sends nothing of its own until then, so it can pause for up to
  three seconds (the keepalive interval) after the change, then resumes.
- **A lost far end** (the remote peer exits after 60 s without hearing the
  client: a long sleep, a long outage) is repaired by the endpoint's existing
  reconnect. The connections that were open are closed, because their far
  halves died with the old peer. The listeners stay, and while the endpoint
  reconnects new connections wait in the listen queue rather than being
  refused. A new connection works as soon as the wire is back.
- **Flow control** is per connection, in both directions: each end advertises
  how much it will buffer (256 KiB), and stops reading its own TCP socket when
  its buffer of unacknowledged bytes is full, so a slow reader slows the sender instead of
  growing memory. Session traffic is sent ahead of forward data in every pass
  of the endpoint's loop, and forward data is cut into small instructions, so
  a download does not sit in front of a keystroke.

## Decisions

### A sibling channel kind, not a generalised `agent` channel

The issue suggested "the same mechanism that agent forwarding is supported".
The mechanism that is reused is everything below the channel: the RFC 0011
envelope and identifier space, the mux endpoint and its reconnect, the remote
`posh-server mux` peer, the cumulative-offset stream primitives, and the
RFC 0011 §9.2 congestion response. What is **not** reused is the `agent`
kind's payload and its engine (`AgentChannelMux`), for these reasons:

1. **The wire.** A TCP stream needs a receive window, a half-close and a
   target on open. The `agent` payload has none, and RFC 0011 §9.1 and §9.3
   require such additions to come as a new kind or a `ver` bump, never as a
   change to the `agent` payload in place. A new kind is additive; a `ver`
   bump is a flag day.
2. **The policy.** An agent channel is the user's signing authority exposed
   to the remote host; it is opened by the server, serviced only while a
   session is attached, announced per request, and elected among endpoints.
   A forward channel is opened by the client and exposes the remote host to
   the client. Almost none of the agent endpoint's rules apply, and the ones
   that do point the other way.
3. **The risk.** The agent path is default-on and carries the operator's
   card. Its lossy-link failures (posh#222, posh#253) are open and their cause
   is not located. Reshaping its engine under an unrelated feature would
   muddy that triage and could change its behaviour for every user.

The cost is two stream engines that share primitives but not code. The
`forward` engine is the more capable one (pipelined sends, a window,
half-close, small instructions), and moving the `agent` kind onto it is the
likely end state; that is filed as a follow-up, not done here.

**posh#222 and posh#253 are not fixed by this change, and a forward does not
share their code path.** The agent kind fast-fails every open channel after
15 s of peer silence and sends up to 32 KiB per instruction, all or nothing;
the forward kind does neither (it stalls and resumes, in 8 KiB instructions).
Whether either trait is the cause of those reports is a theory, not a
finding. What this change adds for that triage is an end-to-end test that
pushes megabytes through a stream channel under loss and compares the bytes;
the same harness can be pointed at an agent channel.

### The endpoint owns the listeners; the invocation holds them

The alternative was a dedicated connection per `posh -N -L` invocation. It
was rejected because it would not let a forward ride a session's connection
(an acceptance item), would bootstrap ssh a second time, and would need its
own reconnect. With the endpoint owning the listener, the data path stays in
one process (TCP socket to UDP socket, no extra local hop), and the
invocation's only job is to keep one local socket open: when it closes, for
any reason including a crash, the endpoint drops the forwards. No pid
probing, as with session refs.

Setting up is all or nothing: if any listener cannot be bound, none is kept
and posh exits non-zero, naming the address that failed and the ports it had
been asked for. A forward that silently does not exist is worse than no
forward.

### `-N` keeps the connection, not the agent

A session invocation holds a session ref on the endpoint, and FDR 0014 makes
agent forwarding serviceable exactly while one is held. A `-N` invocation is
not a session. If it held a session ref, a forward left running would expose
the user's agent to the remote host for as long as it ran, with no terminal
attached: a standing connection, which FDR 0014 offers only as the
operator's named, timed `posh agent keep` (since 2026-12-28); a forward
never serves the agent.

So a forward registration is a separate kind of claim (a **hold**): it keeps
the endpoint and its connection alive, and it does not turn agent service on.
While only holds exist, the endpoint answers every agent open with FAIL, as
it does while lingering. `-A` and `-a` change nothing about that under `-N`.
This is the narrow choice; widening it (an explicit `-A -N` that does
forward the agent) is a later decision for the operator and FDR 0014.

One consequence is inherited, not new: the remote peer of an endpoint that
cannot serve an agent still takes part in the `agent/sock` election (a
session-only endpoint already does today). A `-N` left running from one
machine can therefore hold `agent/sock` on the remote host and answer FAIL
while a session from a second machine could have served. Filed as a
follow-up against the election.

### Forwarding needs the mux endpoint

Forwards ride the endpoint's connection only. With `POSH_MUX=0`, or when the
endpoint cannot be reached or started, `-L` is an error that says so; the
per-invocation connection (the fallback path for sessions) carries no
forwards. One carrier is enough for a first version, and the fallback path is
the one being retired.

### The remote host can refuse

`POSH_TCP_FORWARD=0` in the environment of the remote `posh-server` turns the
feature off on that host: the peer does not advertise the capability, the
client reports forwarding as unsupported, and any open is answered FAIL. It
is the kill switch for a host where connections out of the user's account
should not be this easy; it is read at each (re)connect, so it needs no
deploy.

## Security

The exposure is `ssh -L`'s, stated plainly:

- **On the client machine,** a forwarded port on `127.0.0.1` can be reached
  by every local user and process, not only the one who asked for it. They
  reach the remote service as if they were on the remote host's loopback.
  A non-loopback bind address extends that to the network, and is never the
  default.
- **On the remote host,** the peer connects to the target as the user who
  owns the posh connection, to any host and port that user could reach. The
  client is that user (it bootstrapped the peer over ssh and can already run
  commands there), so this grants nothing new; it is quieter than a shell
  command, which is what `POSH_TCP_FORWARD=0` is for.
- **The remote host cannot open a forward toward the client.** Only the
  client opens `forward` channels (RFC 0017 §1).
- **The agent is not exposed by a forward** (see "`-N` keeps the connection,
  not the agent").
- **Any process with the user's uid on the client machine can ask the
  endpoint for a forward,** as it can already open a session through it. The
  endpoint's socket sits in a `0700` directory and has no finer check;
  FDR 0022's session confinement does not cover it.

## Limitations

- **Local forwards only.** No remote forwards (`-R`), no SOCKS (`-D`), no
  UDP, no unix sockets. RFC 0017 reserves the identifier space for `-R`.
- **In a session, per-connection failures are not shown while the viewport
  is open.** They go to the endpoint's log (`<base>/mux/<key>.log`) at once
  and are printed when posh exits (posh#266): the viewport owns the terminal and
  there is no notice surface for the endpoint to draw on yet. Under `-N` they
  go to stderr as they happen. Setup errors are printed before the terminal
  is taken over, in both modes.
- **`127.0.0.1` only by default,** not `::1`. A browser that resolves
  `localhost` to `::1` first falls back to `127.0.0.1`; `-L [::1]:port:…`
  adds the other listener.
- **Open connections do not survive a reconnect** of the endpoint (a far end
  lost for more than 60 s). They survive roaming and shorter outages.
- **Throughput is modest.** The transport has no selective acknowledgement
  (RFC 0011 §9.1): a lost datagram costs a go-back-N retransmission. Sized
  for a dev server's pages and websockets, not for bulk transfer.
- **Names are resolved on the remote host, one at a time,** in a helper
  thread; a slow resolver delays that connection only.
- **A forward dies with its invocation.** There is no detached form; run
  `-N` under whatever keeps a foreground process alive.

## Tuning Levers

| Lever | Current | Rationale | Change signal |
|---|---|---|---|
| per-channel buffer and window | 256 KiB each way | Bounds memory per connection; large enough that the window is not the bottleneck at dev-server sizes. | Throughput capped by the window on fast links: raise. Memory on a small host: lower. |
| instruction size | 8 KiB | An instruction is lost whole when any of its ~7 datagrams is; small instructions keep that cheap. | Very clean links wanting less overhead: raise. Very lossy links: lower. |
| in-flight bound (AIMD) | starts 64 KiB, 8 KiB to 1 MiB | RFC 0011 §9.2's response, per kind. | Standing queues on slow links: lower the start. |
| concurrent connections | 64 per endpoint | Browsers open several connections per port. | Legitimate use refused with "too many forwarded connections". |
| target connect timeout | 10 s | A dead target should fail the connection, not hang it. | Slow targets time out legitimately. |
| `POSH_TCP_FORWARD=0` (remote) | unset (on) | The remote host's kill switch. | — |
| `POSH_CONGESTION=0` | unset (on) | The existing rollback of the §9.2 response; applies to forwards too. | — |

## Observability

posh emits no metrics to a collector, and this change adds none. What it
adds is on the surfaces that exist:

- `posh mux ls --raw` (the endpoint's status line) gains `holds=`,
  `forwards=` (listeners), `fwd_channels=` (open connections), and
  `fwd_tx=`/`fwd_rx=`/`fwd_retx=` (stream bytes sent, received and
  retransmitted on the current wire).
- The endpoint's log gains a line per forward set up and torn down, per
  failed connection (with the remote's reason), per connection refused at the
  64-connection bound, and one when a dead wire closes open connections.
- The remote peer's status line and SIGUSR2 dump gain `tcp_forward=`,
  `fwd_channels=`, `fwd_tx=` and `fwd_rx=`; its log gains a line per channel
  opened and per failed connect.

Not built: a line when a connection sits window-blocked for seconds (noted
on posh#266, with the other things a user is not yet told). What
would be worth measuring if posh grew a metrics sink: forwards open, bytes
each way, retransmitted bytes, and time spent window-blocked.

## Testing

Unit: the `-L` grammar; the payload codec; the stream engine in virtual time
(open, both half-closes, loss, reordering, the window, the probe, the lost
final acknowledgement).

End to end (`remote::mux::forward_e2e`), in-process over loopback UDP with
the real endpoint loop and the real remote peer loop: an HTTP request through
each of two forwards; megabytes in both directions through an impairment
relay with 2% datagram loss, the bytes compared, a reader that starts late,
and a keystroke on a session of the same connection acknowledged meanwhile
(measured on the development host, debug build: 80 keystrokes during a 5 MiB
transfer, the slowest acknowledged in 113 ms); a refused target; a taken
local port; a remote that does not serve forwarding; an endpoint too old to
know the verb; a change of the client's address mid-connection; and a
rebuilt wire, after which a new connection through the same listener works.
RFC 0017 "Conformance Testing" maps each requirement to its test.

Not tested by automation: a real ssh bootstrap to a second host and a real
network change. The first use on a real host is that test.

## More Information

- **RFC 0017** (`docs/rfcs/0017-tcp-forward-channels.md`): the wire contract.
- **RFC 0011**: the envelope, the identifier space and the congestion
  response this rides on. **FDR 0014**: the mux endpoint, and the agent
  serviceability rule `-N` deliberately stays outside of.
- **posh#264**: the request and its acceptance list.
- Follow-ups: posh#265 (remote and dynamic forwards), posh#266 (forward
  notices in the session viewport), posh#267 (the `agent/sock` election and
  endpoints that cannot serve), posh#268 (the lossy-link stream test pointed
  at agent channels, then whether the `agent` kind moves onto this engine).
