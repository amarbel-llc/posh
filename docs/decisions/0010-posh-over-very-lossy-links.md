---
status: exploring
date: 2026-12-29
decision-makers: sfriedenberg
---

# posh over a very lossy link: what stalls, and the order to fix it

A study (posh#282). It measures posh on an emulated bad link, says which
phase stalls, and proposes an order of fixes. It decides nothing: each
fix becomes its own issue once the operator has chosen. No code changed
under this record except the measuring recipe.

## Context and Problem Statement

The operator, 2026-12-29, on an extremely limited connection where posh
barely works: "explore bootstrapping without ssh entirely as well as other
opportunities to improve performance over extremely lossy connections".

Two questions:

1. **Joining.** Why does starting or joining a session take so long on a
   bad link (posh#250), and what would a start without ssh need (posh#281,
   posh#146)?
2. **Living in a session.** What does an established session cost on such a
   link, and where does it waste the link?

## How it was measured

`just explore-lossy-link RTT LOSS RATE SSH ...` (justfile, `explore`
group). Everything runs in a private user, network and pid namespace whose
only interface is its own loopback; netem on that loopback adds
`delay RTT/2` (each packet crosses it once), `loss LOSS%` on every packet,
and `rate RATE kbit` on one queue shared by both directions, like a
half-duplex radio link. The host's interfaces are never touched.

- `ssh=real` runs a real OpenSSH server inside the namespace with a
  throwaway host key and user key, so the bootstrap pays its real TCP cost
  on the bad link. `ssh=stub` runs the remote command locally: posh's own
  cost only.
- **join**: from `ph 127.0.0.1:bench` to the session's first screen, cold
  (no endpoint, no session).
- **echo**: type `echo $((7000+i))` and Enter, time until the screen shows
  the line `700i`, which only the server can produce (local echo cannot
  fake it). Five samples.
- **bytes per minute**: bytes offered to the link (netem's sent plus
  dropped), both directions, over 60 s with a still screen (idle), with
  the session printing the time once a second (active), and after the
  viewer has left while the session and endpoint stay (gone).
- One run per point (time allowed one). The numbers show the shape; a
  difference under about one RTT is noise.

## Results

### Join, key to echo, bytes per minute

| RTT / loss / rate | ssh | join | echo (5 samples, ms) | idle B/min | active B/min | gone B/min |
|---|---|---|---|---|---|---|
| 0 / 0 % / none | real | 0.46 s | 43 81 77 78 91 | 9 330 | 48 929 | 2 760 |
| 500 ms / 10 % / 50 kbit | real | 11.9 s | 866 842 1592 870 878 | 8 178 | 73 114 | 177 319 |
| 1 s / 30 % / 50 kbit | real | 32.4 s | 1343 2334 1367 1353 2361 | 6 815 | 56 916 | 174 646 |
| 1 s / 30 % / 50 kbit | stub | 4.3 s | 1356 1332 3360 1368 1379 | 7 319 | 57 984 | 175 251 |
| 1 s / 30 % / none | real | 57.2 s | 1322 1302 2317 1282 2239 | 9 242 | 53 930 | 271 284 |
| 2 s / 30 % / 50 kbit | real | failed after 138 s | — | — | — | — |
| 2 s / 50 % / 50 kbit | real | none within 600 s | — | — | — | — |
| 2 s / 50 % / 50 kbit (`POSH_CONNECT_TMOUT=0`) | stub | 11.5 s | 4371 2341 4349 6355 2323 | 6 039 | 43 000 | 172 271 |

A 50 kbit/s link carries at most 375 000 B/min.

### Where the join time goes

Cold join, ssh leg against the rest (from the run's own timeline):

| RTT / loss / rate | ssh leg | posh after ssh |
|---|---|---|
| 500 ms / 10 % / 50 kbit | 10.5 s (14.0 s in an earlier run) | 1.2 s |
| 1 s / 30 % / 50 kbit | 29.8 s | 2.4 s (2 OPEN sends) |
| 1 s / 30 % / none | 41.1 s | 16.1 s (session confirmed after 1.0 s, then 15 s with no full frame) |
| 2 s / 30 % / 50 kbit | endpoint ssh killed by `ConnectTimeout=10` at 12 s; the fallback ssh failed at 138 s ("Connection timed out during banner exchange") | — |
| 2 s / 50 % / 50 kbit | endpoint ssh failed at 52 s; the fallback ssh had not finished at 600 s (`POSH_CONNECT_TMOUT=0`) | — |

## Findings

1. **The ssh leg is the join.** On every lossy point it is 72 to 100 % of
   the join time, and at 2 s / 30 % and worse it does not finish at all,
   while posh's own part (the `stub` rows; 1.3 s at 500 ms / 10 % in a
   30 s-window run) joins in 1 to 12 s on the same links. One fresh ssh login is a TCP handshake plus about 12 kB of key
   exchange and authentication in many round trips; under loss TCP backs
   off (1, 2, 4, 8 s) and on 50 kbit/s each lost segment costs a full
   retransmission timeout.
2. **The endpoint's `ConnectTimeout=10` turns a slow ssh into two.** The
   mux endpoint's bootstrap ssh gives up at 10 s of TCP connect; posh then
   falls back to a per-invocation ssh without that bound, which starts the
   whole handshake again from zero (2 s rows). *Fixed by posh#290:* the
   bound is now 60 s (`POSH_MUX_CONNECT_TMOUT`, `0` for none), and a
   bootstrap ssh that still times out is final, with an error that names
   the lever, instead of a second ssh. Re-measured at 2 s / 30 % / 50 kbit
   with `ssh=real` (one run): the ONE bootstrap ssh finished at 73.1 s,
   the session was confirmed 2.1 s later after 4 OPEN sends, and the join
   took 76.4 s; before, the same point never joined (the fallback ssh
   failed at 138 s). Key to echo 2.3 s; idle 9.7 kB/min, active
   37.6 kB/min, after the viewer left 6.0 kB/min. A 73 s join is still
   the ssh leg; posh#285 (a start without ssh) is the remedy for that.
3. **A viewer exit floods a slow link (filed as posh#283).** After the
   viewer leaves, the local mux endpoint sends a burst of 103-byte
   datagrams that grows with the round trip: 242 at 100 ms, about 1 370
   (140 kB) at 500 ms, all within 5 s, none at 0 ms, and about 14 500
   offered in 30 s at 500 ms / 10 % loss, where a lost reply keeps it
   going. On a 50 kbit/s link the loss-free burst alone takes about 23 s
   to drain, so the `gone` column is the link full for the whole window,
   and the remote got the channel CLOSE 28 s late. Anything that follows
   on the link, a rejoin included, waits behind it. This is likely part of
   what posh#250 reports as "joining is slow". The cause was in the
   viewer, not the endpoint: a hung-up terminal reads end-of-file on every
   poll, and each one sent the shutdown again, once per loop pass until
   the server's answer came back. Fixed with this record: only the first
   end-of-file sends, and stdin is no longer polled while winding down.
   Re-measured at 500 ms with the fix: 4 packets in the first 5 s after
   the viewer left (about 1 370 before), 3 kB/min for the window.
4. **The first full frame can wait 15 s after the session opens** (1 s /
   30 % row): the session was confirmed at 1.0 s and the client then held
   only empty frames for 15 s. Not root-caused here; it matches the
   "first message lost, slow first retransmit" finding of
   `docs/plans/2026-11-04-connect-followups-2-4.md`, which is planned but
   not built.
   *Built in posh#284 (2026-12-29):* the viewer resends its first message
   on the RTO until a frame comes; the endpoint sends the first OPEN twice
   and the first session message right behind each OPEN; and a viewer whose
   endpoint is connected no longer gives up at 15 s (the endpoint's own
   OPEN budget bounds it). Re-measured with `ssh=stub`, three runs each:
   1 s / 30 % / 50 kbit joins in 1.26 to 1.28 s (4.3 s in the row above);
   2 s / 50 % / 50 kbit joins in 2.5, 4.7 and 2.6 s with posh's default
   timeout (the row above needed `POSH_CONNECT_TMOUT=0` and took 11.5 s).
   The earlier rows are one run each, from another day, so this is not a
   same-hour comparison.
5. **Key to echo is about 1.3 RTT, plus one RTO per lost packet.** At
   500 ms RTT 0.85 s; at 1 s 1.3 s with outliers at 2.3 s; at 2 s 2.3 to
   6.4 s. The retransmission timeout is capped at 1 s (`MAX_RTO`,
   `remote/datagram.rs`; the mux transport clamps the same way), so on a
   2 s link every packet is sent again before its acknowledgment can
   arrive: that doubles what a keystroke costs, but also acts as
   redundancy under loss. Local echo (prediction) hides most of this for
   typing; it cannot hide command output.
6. **An idle session is cheap; an active one is not.** Idle costs 6 to
   9 kB/min (about one packet a second: heartbeats and probes), about 2 %
   of a 50 kbit/s link. A screen that changes once a second (one line of
   `date`) costs 43 to 73 kB/min, 12 to 20 % of the link, and 3 to 4 times
   what the same output costs on a clean link (`active`, 0 ms row,
   49 kB/min with no retransmissions at all for comparison). Each frame
   carries a whole diff; a lost frame is resent as a newer diff.

### The issues named in posh#282, on master at ef32d6d7

Checked against the code and history (no issue is closed):

| issue | state on master | for a lossy link |
|---|---|---|
| #281 start without ssh | design only | removes finding 1 |
| #146 0-RTT handshake | design only | removes finding 1; needs a security review |
| #250 lossy join is slow | not fixed; analysed in `docs/plans/2026-11-04-slow-connect-poor-links.md` | findings 1 to 4 |
| #211 every attach re-bootstraps | partly: logging added (3545dc70), cause unknown | a re-bootstrap is finding 1 again |
| #253 forwarded agent goes stale | not fixed | agent use on a bad link |
| #222 agent protocol errors | not fixed | same |
| #196 agent wedged after a fault | partly: diagnostics (3916a6bb) | same |
| #142 selective ack for agent channels | telemetry only | same |
| #268 lossy stream test for agent channels | not fixed | a 32 KiB agent reply is ~27 datagrams, lost whole if one drops |
| #262 echo odd at high latency | not reproduced yet | finding 5 |
| #197 predicted text walks back | partly (d5b66e87, 151679c8) | cosmetic, worse at high RTT |
| #91 adaptive echo hidden | not fixed; off the default model | none on the default `always` |
| #90 client stuck rejecting diffs | recovered by the wedge watchdog (d328c896); cause open | wasted resends |
| #117 base mismatch wedge | likely fixed, waiting on a re-test | — |
| #189 second frame within one RTT forces a keyframe | fixed in code (2923b5d9, last 8 bases kept) | helps at 0.5 to 2 s |
| #169 input queued without bound in an outage | not fixed (`mux.rs`, `s.queued.push`) | long outages |

## Options

### Part 1: start and join with less ssh, or none

What ssh gives a posh start today, and what each option puts in its place:

| ssh gives | A: ssh, rarely | B: posh listener over UDP | C: first message by chat |
|---|---|---|---|
| host identity | ssh known_hosts | a pinned host static key (from the first ssh start, or a published one) | the host's chat identity, plus a signature |
| user authentication | ssh keys, agent, card | the user's static key in an allow list kept by the host | the user's chat identity, plus a card signature |
| the account and environment | sshd's login | the listener runs as that user already | the host agent runs as the user |
| starting `posh-server` | ssh exec | the listener starts it | the host agent starts it |
| a secret channel for the session key | the ssh channel | the handshake's own keys | the reply, encrypted to the user |
| works on a host with nothing new | yes | no: a service per user | no: a chat agent per host |

**A. Keep ssh, need it rarely (cheap).** The warm path, a lingering mux
endpoint, already joins without ssh. Make it linger: a longer
`POSH_MUX_PERSIST` (60 s then; one hour for every host since the
operator's ruling r-0a05fb on posh#291, 2026-12-29) on a host flagged as on a bad link, or
always while the operator's client host is up, and a longer
`ControlPersist` for the shared master. Fix #211 so that a lingering
endpoint is actually reused. Drop the `ConnectTimeout=10` fallback loop
(finding 2) in favour of one ssh with a longer bound. None of this changes
what is trusted.

**B. An always-on posh listener over UDP (large).** A per-user service on
the host that answers a Noise IK style handshake (#146): one round trip,
each message one datagram, so loss costs a resend of one packet, not a TCP
back-off. Needs: the listener and who may talk to it (an allow list of
user keys), the host key pinned by the client, replay protection on the
first message (a timestamp or counter, as WireGuard does), a cost on
unauthenticated packets so it cannot be used for amplification, and a
security review. posh then owns authentication, which today it
deliberately does not.

*Worked out in FDR 0026 (posh#281, 2026-12-29):* trust comes from the
operator's card through papi's signed root and piggy's short-lived session
leaves, not an allow list kept by posh; the host's key is certified under the
same root, not pinned. A timing model of the handshake on this ADR's link
joins in 0.7 s, 2.2 s and 3.3 s (median) at 500 ms / 10 %, 1 s / 30 % and
2 s / 50 %, where the ssh leg takes 10.5 s, 29.8 s and does not finish; a
QUIC-shaped design takes 2.4 s, 5.9 s and 11.9 s. Not built.

*Ruled 2026-12-29 (r-d86bbf):* option B is to be built as FDR 0026's
Design N: the published Noise IK handshake on the cards' P-384 keys, in a
small fork of the Rust Noise library that adds P-384. Its first step is
posh#285 and the fork is posh#286. Option C below is worked out in FDR 0026
as Noise IK carried in chat messages; it was not chosen. A connection that
is already open answers in about one round trip, but one that must log in
again costs about what ssh costs.

**C. Send the first message through a chat server (large, mostly not
posh's).** The client asks the host's agent over XMPP (#281) to start
`posh-server`; the reply carries the port and the key, encrypted to the
client. The chat connections are already up, so the start costs one
message each way through the chat server rather than a handshake on the
bad link; but those are TCP too, so on the bad link they suffer the same
loss, only without a fresh handshake. Trust comes from the chat
identities and a card signature. The host agent and its protocol belong
to the chat and card repositories; posh would only consume a
port-and-key reply.

### Part 2: an established session on a bad link

| fix | size | what it buys |
|---|---|---|
| stop the viewer-exit flood (#283) | cheap once the sender is found | gives back the whole link after every exit; likely part of #250 |
| first frame without the 15 s wait (connect follow-ups 3 and 4) | cheap, planned | joins 1 to 15 s sooner under loss |
| no 15 s first-frame cliff while the link progresses (follow-up 2) | cheap, planned | no second bootstrap on a slow but live link |
| RTO cap above the RTT (`MAX_RTO` 1 s) | cheap | halves resends on a 2 s link; to be measured, because the duplicate also hides loss |
| cap input queued in an outage (#169) | cheap | bounded memory and a bounded burst on reconnect |
| send small input packets twice | small | key to echo stops paying one RTO per lost keystroke at 10 to 50 % loss |
| frame rate bound by the link (send fewer, newer frames when the link is full) | medium | `active` stops costing 3 to 4 times the clean link |
| agent channels: lossy test (#268), then selective ack (#142) or the forward stream engine | medium to large | agent use on a bad link (#222, #253, #196) |

## Recommended order

Cheap first, each its own issue, each measured again with
`explore-lossy-link` before and after:

1. **#283, the viewer-exit flood.** It wastes the most link of anything
   measured and it hits every user on a link over about 100 ms.
2. **Connect follow-ups 4, 3 and 2** (`docs/plans/2026-11-04-connect-followups-2-4.md`),
   already planned test-first: first data with the OPEN, faster first
   resend, no cliff while progressing. Together with 1 they are posh's
   whole share of the join (the `stub` rows).
3. **Option A: need ssh rarely.** A long endpoint linger and master
   persist for a bad link, one ssh with a longer bound instead of the
   `ConnectTimeout=10` fallback, and #211. This removes the ssh leg from
   every join but the first after a reboot.
4. **Send small input packets twice, and an RTO cap above the RTT.** Both
   are local to the transport; measure each.
5. **Agent channels**: #268 first, then decide #142.
6. **Option B or C** only if 1 to 4 leave the first join too slow for the
   operator. B is posh's own and the faster path on the bad link; C keeps
   authentication out of posh but stays on TCP. Either needs its own ADR
   and a security review; ssh stays the fallback.

## Questions for the operator

- Is a first join after a reboot of 30 s to a few minutes acceptable if
  every later join is warm (option A), or must the first join be fast
  too (B or C)?
- If B or C: is posh owning authentication (B) acceptable, or must the
  first message go through the chat path (C)?

## What a fix would let us measure

Each fix should export, through the existing debug log or stats-me: join
phase times (ssh, OPEN to confirm, confirm to first full frame),
retransmissions per channel, and bytes per channel per minute, so the
before and after of each step can be compared on the operator's real link
as well as on the emulated one.
