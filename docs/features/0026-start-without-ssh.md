---
status: proposed
date: 2026-12-29
promotion-criteria: "DESIGN ONLY (posh#281). Nothing here is built. The
  operator chose Design N on P-384 (r-d86bbf, 2026-12-29). To
  `experimental`: the commit that lands its first step (posh#285, on the
  snow fork of posh#286), after piggy and papi have answered the points
  under 'What other repositories must provide', and after a security
  review by a party that did not write the handshake."
---

# Start a session without ssh: trust from the operator's card, a handshake made for lossy links

## Problem Statement

Today every cold start of a remote posh session runs ssh first. ssh logs in,
runs `posh server`, and reads back one line, `POSH CONNECT <port> <key>`.
After that, posh talks UDP on its own. ssh's only product is that line.

ADR 0010 measured what that costs on a bad link. The ssh leg is 72 to 100 %
of the join time on every lossy point. At 2 s round trip and 30 % loss it does
not finish at all. posh's own part joins in 1 to 12 s on the same links.

Each ADR 0010 row is one run, not a median. "posh's own part" is the
`stub` row (ssh replaced by a local command) where ADR 0010 has one, and
otherwise the time after ssh finished in the real-ssh run.

| RTT / loss / rate | join with real ssh | ssh leg alone | posh's own part |
|---|---|---|---|
| 500 ms / 10 % / 50 kbit | 11.9 s | 10.5 s | 1.2 s (after ssh, real-ssh run; no stub row) |
| 1 s / 30 % / 50 kbit | 32.4 s | 29.8 s | 4.3 s (`stub`) |
| 2 s / 30 % / 50 kbit | failed after 138 s | did not finish | — |
| 2 s / 50 % / 50 kbit | none within 600 s | did not finish | 11.5 s (`stub`, with `POSH_CONNECT_TMOUT=0`) |

posh#284 (in progress) is expected to shrink posh's own part.

This record designs a start with **no ssh at all**. The host learns who the
user is from the operator's hardware card, as papi publishes the card's root
keys. The client learns who the host is from the same root. The exchange that
replaces ssh is one round trip of UDP datagrams, each of which may be lost,
repeated or reordered.

**Nothing here is built.** The record compares designs, measures a model of
each on the emulated link of ADR 0010, and asks the operator to choose.

### User story

*As the operator, I want to start and join posh sessions over a connection so
bad that ssh does not get through, so that I can keep working from wherever I
am.*

### What changes for the operator, in one example

Today, on a 1 s / 30 % link:

```
$ ph build-host:work
(30 seconds of "connecting", or a failure)
```

With the first step of Design B, once per host and once per week:

```
$ posh listen enroll build-host        # once per host, over ssh, on a good link
$ piggy agent --holder ...             # once per week or per reboot: one card tap
$ ph build-host:work                   # every join: no card, no ssh
(about 2 s of handshake, then posh's own 4 s)
```

The names of the new commands are placeholders; the record decides only the
shape.

## Words used here

| word | meaning |
|---|---|
| client machine | the machine the operator types on |
| host | the machine the session runs on |
| the operator's card | a PIV smart card; each of the operator's cards has its own P-384 CA key in slot 82 |
| card root | the set of the cards' CA keys, listed in papi's signed root (papi RFC 0001 §16, "the signer file"), with a root version and a sequence that only grow |
| holder | a piggy agent on the client machine that holds a software intermediate key, certified by the card, and issues short-lived leaves with no card (piggy-ca(1)) |
| session leaf | a short-lived X.509 certificate for a key on the client machine, issued by the holder |
| host leaf | an X.509 certificate for the host's static key, issued under the card root |
| listener | the new process on the host that answers the handshake; it runs as the user, one per user |
| endpoint | posh's existing client-side mux endpoint (FDR 0014) |

## 1. What exists, and what is reused

| what | reused? | how, or why not |
|---|---|---|
| posh's datagram AEAD (`remote/crypto.rs`: AES-128-GCM, direction bit and 63-bit counter, 64-entry replay window) | **yes, unchanged** | The handshake's product is exactly what `POSH CONNECT` hands over today: a port and a 128-bit key. Everything after it is untouched. |
| posh's mux endpoint, RFC 0011 channels, roaming, RFC 0015 resume | **yes, unchanged** | The listener replaces only "ssh runs `posh server agent` and prints a line". |
| RFC 0011 §9.4 key update (posh#145) | **unblocked** | A key update becomes "run the handshake again on the open connection": a fresh ephemeral, which also gives forward secrecy. Not part of the first step. |
| papi's signed root, the signer file (§16) | **yes, as the trust anchor** | It lists every card's CA key, with `(root version, sequence)` that must only grow (§16.4 rule 7) and a `not-after`. The listener and the client keep the last accepted copy and its pair, as §16.3 says a holder must. papi itself warns that a key is not trusted because it is listed (§1.2): trust is the signed root, never the document. |
| papi's document signature (§10) | no | It binds authorship, not freshness (§10, Security Considerations), and its key is one the document itself lists. Fine for display, not for login. |
| papi's cardless proof (§5.4: an OpenSSH certificate signed by the published 9A key) | no | It is P-256, an ssh format, and signed by the authentication slot. The card root's end state is P-384 CA keys in slot 82. Named here because it is the nearest existing thing. |
| papi `ssh-sync` (FDR 0005, proposed) | no | It writes `authorized_keys` for sshd. The point is to need no sshd. |
| piggy-ca's session hierarchy (card root, holder intermediate, session leaf) | **yes, for the client** | Built for exactly this: the card signs an intermediate (days); the holder issues leaves (hours) with "no card, no PIN, no touch" (piggy-ca(1)). A join then needs no card. |
| piggy-ca's server leaves (`serverAuth`) | **yes, for the host**, with a change | piggy-ca issues them, but the session hierarchy cannot (its intermediate is `clientAuth` only). A host leaf needs a separate root or the pilot root. To be settled with piggy (below). |
| piggy's minted keys (RFC 0014) | **yes, where it runs** | A leaf key that lives only in the holder's memory and is not exportable. What matters as much is where the holder's **intermediate** key lives, since it issues leaves with no card; piggy-ca(1) says a holder restart loses its keys, which suggests memory only, but that is to be confirmed by piggy (below). |
| piggy's signed acts (RFC 0013/0016) | **yes, for revocation** | A withdrawal act names an intermediate or leaf by digest. piggy says where verifiers obtain revocations "is the consumers' concern": this record names a place (§3). |
| markl-id (every key, signature and digest names its algorithm) | **yes** | On the wire in a compact binary form (§6). |
| Noise (IK, NK) | **B takes the shape; Design N takes the protocol** | One round trip, the initiator knows the responder's static key, the initiator's identity is encrypted. The Noise specification defines only Curve25519 and Curve448 for DH; the Noise project's working document "MLKEM for Noise" adds P-384 and ML-KEM, but no library posh uses implements P-384 (see Design N). With X25519, or with P-384 through a small fork of `snow`, and the P-384 card chain as the identity, Noise IK works unmodified, the leaf signing the client's static key (as libp2p does): Design N. |
| HPKE (RFC 9180) | **yes, as the building block of Design B** | A reviewed, standard "encrypt to a static public key" with named, replaceable KEM, KDF and AEAD identifiers, including DHKEM(P-384) and post-quantum KEMs. |
| WireGuard | **the ideas, not the software** | One round trip; a timestamp that must grow per peer, against replay (TAI64N); `mac1` keyed by the responder's public key, so a stranger gets silence; a cookie reply under load. The software is not reused: it is Curve25519 only, works at the IP layer and needs root. |
| QUIC with TLS 1.3 (RFC 9000/9001), DTLS 1.3 | **Design Q** | Reviewed and complete, with mutual X.509 certificates. Costs more round trips and datagrams (measured below). |
| a tailnet | no | Not every host or network has one; card-gated tailnet join is still `exploring` in papi. Where one exists, the listener may be bound to it (§5). |
| the first message by chat (ADR 0010 option C) | compared only | Out of scope (posh#281). Its chat legs are TCP, so they suffer the same loss. |

## 2. Threat model

**What is protected:** a shell as the operator's account on a host, and the
contents of sessions.

| who | can | must not be able to |
|---|---|---|
| a stranger on the internet who finds the UDP port | send any datagram, from any address | learn that a listener is there; make it do work beyond a hash; use it to amplify traffic to a third party; log in |
| an on-path observer (sees everything) | record every datagram | learn the session key or the contents, even after a later theft of the host's static key; learn who logs in, **unless** it later steals the host's static key (the leaf and the request are sealed under the ephemeral-static secret only, as in Noise IK); replay a recorded start to any effect |
| an observer who records now and has a quantum computer later | record every datagram, break X25519 and P-384 later | **not protected until the hybrid post-quantum step.** RESP (or N's msg2) carries posh's transport key itself, so a recorded handshake reveals the key and with it the whole recorded session, not only who logged in. The transport key is the asset at stake. This holds for B and N alike, and for today's ssh bootstrap |
| an on-path attacker (changes and drops datagrams) | drop, delay, repeat, reorder | anything beyond denying service, which no protocol prevents |
| whoever controls papi's web server | serve any document | grant a login: the root must carry the cards' signatures, and its version must not go back |
| a thief of a powered-off client machine | read its disk | log in. This holds only if neither the leaf key nor the holder's intermediate key is on disk; the leaf's is memory only (RFC 0014), the intermediate's is to be confirmed by piggy |
| a thief of a running, unlocked client machine | use the holder | log in after the intermediate expires (days), or after the operator revokes it, whichever is first |
| another user on the host | send datagrams to my listener | log in as me: my listener trusts only my card root |

**Out of scope:** a stolen card together with its PIN; a compromised host,
**for that host only** (it already has the account there; it must gain
nothing on any other host, §3 "Roles"); the operator's own client machine
compromised while it is in use.

## 3. Trust, in both directions

```plantuml
@startuml
title Who trusts whom (Design B and Design Q alike)
skinparam componentStyle rectangle
actor "operator" as op
node "the operator's cards" as card {
  [slot 82 CA key, per card] as ca
}
cloud "papi" as papi {
  [signed root\n(signer file, §16)\nroot version, sequence, not-after] as root
}
node "client machine" as cm {
  [holder\n(piggy agent --holder)] as holder
  [session intermediate\n(clientAuth, days)] as inter
  [session leaf\n(hours, key in holder memory)] as leaf
  [posh endpoint] as ep
  [cached root + host leaves] as ccache
}
node "host" as h {
  [listener (runs as the user)] as lst
  [host static key + host leaf\n(serverAuth)] as hleaf
  [cached root\n(last accepted version, sequence)] as hcache
}
op --> card : PIN + touch, about weekly
ca --> root : each card signs the root
ca --> inter : signs (card tap)
holder --> leaf : issues, no card
inter ..> leaf : chains to
ca --> hleaf : signs, once per host
root --> hcache : fetched, anti-rollback
root --> ccache : fetched, anti-rollback
ep --> lst : handshake: leaf chain + signature
lst ..> hcache : verifies the chain ends at a key in the root
ep ..> ccache : verifies the host leaf ends at a key in the root
@enduml
```

### The host knows the user

1. The listener runs as one user, say `alice`. Its configuration names one
   trust anchor: the card root of `alice`'s papi, by its signed root. Nothing
   else: no list of keys kept by posh.
2. A client proves itself with a session leaf, the holder's intermediate, and
   a signature by the leaf key over the whole handshake (§4).
3. The listener checks: the chain verifies; the intermediate is signed by a CA
   key that the current root lists and has not withdrawn; neither certificate
   has expired by the host's clock; the intermediate's digest is not in the
   revocation list (below); the signature verifies.
4. **Who may log in as which account:** anyone holding a valid chain under
   `alice`'s root may log in as `alice`, and only as `alice`, because that is
   the only account the listener can start a process as. A host with two
   users runs two listeners with two roots. There is no root-owned daemon and
   no mapping table. If the operator wants a narrower rule (only the leaves of
   one zone or OU, only some client machines), the listener can match the
   intermediate's name constraints; that is a later refinement, and an
   operator decision.

### Roles: which CA key may sign which kind of certificate

Client chains and host leaves end at keys listed in the **same** signed root.
Without a rule, a host leaf and its static key, stolen from one compromised
host, could sign an INIT and log in as `alice` on every other host. So both
sides check the role, not only the chain:

| presented as | must chain to | must carry | refused otherwise |
|---|---|---|---|
| a client (session leaf + intermediate) | a CA key the root marks as a **session** CA | EKU `clientAuth` on leaf and intermediate | a host leaf, a leaf from the host CA |
| a host (host leaf) | a CA key the root marks as a **host** CA | EKU `serverAuth` | a session leaf, a leaf from a session CA |

The root must therefore say which of its keys signs which role. That is a
change to papi's signed root or to piggy's profiles (below); until it exists
the listener and client each configure the two CA key sets separately.

### The user knows the host

1. The host holds a static key pair for the handshake, generated on the host
   by the listener's user. The card certifies it once, with a host leaf
   (`serverAuth`, the host's name as its subject alternative name). The
   session hierarchy cannot issue it (its intermediate is `clientAuth` only
   and neither of its CAs issues server leaves), so the host leaf needs its
   own root key, listed in the same signed root; piggy owns that choice.
2. The client checks that the host leaf chains to a host CA key in its cached
   root, carries `serverAuth` (the roles table above), and that the name in
   the leaf is the name the operator typed. It does not
   pin a key: a host that rotates its key presents a new leaf under the same
   root and is accepted.
3. **First contact.** The client needs the host's static key before it sends
   the first message (that is what makes the exchange one round trip). Three
   ways, in order of preference:
   - **at enrollment** (`posh listen enroll HOST`, over ssh on a good link, or
     once on site): the client copies the host leaf into its cache. This is the
     first step's only way.
   - **from papi** (a change to papi: publish host leaves, or their digests,
     beside the root): no ssh at all, ever. Not available today.
   - **over the link** (a HELLO flight: the client asks, the host sends its
     leaf, two datagrams): one more round trip, once per host. Allowed only
     within the amplification bound of §5.

### Revocation

A leaf lives hours and an intermediate days, so expiry is the usual bound.
For a stolen running laptop that is not enough: an intermediate can be valid
for days.

- The operator signs a **withdrawal act** (piggy RFC 0013/0016) naming the
  intermediate's digest.
- Hosts learn of it from a revocation list beside papi's root, fetched with the
  root (a change to papi, named below). The listener refreshes the root and
  the list every 15 minutes (a proposed figure, the operator's to change), so
  a revocation takes effect within 15 minutes of reaching papi on every host
  that can reach papi. Until papi carries a list, the operator pushes a
  revocation by hand (`posh listen deny DIGEST`) or stops the listener; on the
  bad link that needs a way into every host, which is ssh, so the by-hand path
  is a stopgap for good links only.
- What a thief can do before that: log in as the operator on every host that
  trusts the root, until the intermediate expires or the revocation arrives. This is the main cost of
  "no card per join". Shorter intermediates (one day instead of seven) cut it,
  at one card tap per day; an operator decision.

## 4. Design B: a posh handshake made of HPKE and a signature

One round trip, one datagram each way. Modelled on Noise IK and WireGuard,
built from standard pieces: HPKE (RFC 9180) to encrypt to the host's static
key, an ECDSA P-384 signature to authenticate the client, HKDF to derive keys.

```plantuml
@startuml
title Design B: a start with no ssh (one round trip)
participant "posh endpoint\n(client machine)" as C
participant "listener\n(host, runs as the user)" as L
participant "posh server agent\n(spawned by the listener)" as S
note over C: has: cached root, host leaf,\nsession leaf from the holder
C -> L : INIT (one datagram, 1150 B, padded)\nmac1 = MAC(hash(host public key), datagram)\nHPKE enc to host static key\n+ client ephemeral key\n+ sealed { timestamp, session leaf, intermediate digest,\n          request, signature by the leaf over the transcript }
note over L: 1. mac1 wrong: drop, silently\n2. under load and no valid mac2: COOKIE reply\n3. open HPKE, check timestamp > last seen for this leaf\n4. verify chain to the root, revocation, signature
L -> S : spawn, as `ssh host posh server agent` does today
S --> L : POSH CONNECT <port> <key>
L -> C : RESP (one datagram, about 300 B)\nhost ephemeral, sealed under keys from\nHPKE secret + ephemeral-ephemeral secret:\n{ port, key, server identity }
note over C: the posh endpoint continues exactly as after\nreading POSH CONNECT today
C -> S : posh UDP transport (unchanged)
@enduml
```

### The messages

**INIT** (client to host), one datagram, at most 1200 bytes:

| field | bytes (P-384) | why |
|---|---|---|
| type, version | 2 | |
| sender index | 4 | names this attempt; RESP echoes it |
| host key digest | 16 | which of the host's keys (rotation) |
| suite tags (KEM, KDF, AEAD, signature, digest) | about 6 | each a compact markl tag (§6) |
| HPKE encapsulated key, DHKEM(P-384) | 97 | the ephemeral-static secret |
| sealed: client ephemeral public key | 97 | for forward secrecy, answered in RESP |
| sealed: timestamp (TAI64N) | 12 | replay (below) |
| sealed: session leaf (DER) | about 550 | the client's identity, hidden from observers |
| sealed: intermediate digest | 34 | the intermediate travels only when the host lacks it |
| sealed: request (target session, flags) | about 50 | no account field: the listener can only be one account, so a field that could disagree is left out |
| sealed: signature by the leaf over everything above and the host key digest | 96 | client authentication, bound to this host |
| AEAD tag | 16 | |
| mac1 | 16 | keyed by a hash of the host's public key: a stranger who does not know it gets silence |
| mac2 | 16 | the cookie under load, else zero |
| padding | to 1150 | every INIT has the same length; a shorter datagram is dropped before any reply of any kind (§5) |
| **total** | **1150, fixed** | fits one datagram |

**RESP** (host to client), one datagram: type, the two indexes, the host's
ephemeral public key (97 B), and sealed `{ port, key, server identity, the
listener's time }`, about 250 to 300 bytes. **It is smaller than INIT**, so the
listener never amplifies.

**COOKIE** (host to client, only under load): about 64 bytes, a value bound to
the client's address and a secret that changes every two minutes, encrypted to
the client as WireGuard does. The client sends INIT again with it in `mac2`.

**CERT** (client to host, only when the host lacks the intermediate): the
intermediate (about 650 B) in its own datagram, sent beside INIT. The host
keeps verified intermediates by digest, so this happens once per intermediate
per host, about weekly.

### Keys

```
s1 = HPKE context secret       (client ephemeral x host static; only the host can open INIT)
s2 = ECDH(client ephemeral, host ephemeral)      (forward secrecy)
k  = HKDF(salt = hash(transcript), ikm = s1 || s2)  -> the key that seals RESP
```

The host is authenticated implicitly: only the holder of the host's static
private key can open INIT and so produce a RESP the client can open (Noise
IK's argument). The client is authenticated explicitly by its signature,
which covers the host key digest, so an INIT made for one host cannot be
played to another.

In the first step, RESP carries the existing random 128-bit key from
`posh server agent`. Because RESP is sealed under `k`, which depends on `s2`,
a later theft of the host's static key does not reveal it. A later step may
derive the transport key from `k` directly (and so supply key update,
posh#145).

### Replay of INIT

A recorded INIT, played again, would open fine. Four rules:

1. **The same bytes again within 60 s** are a resend by the real client (it
   resends on loss). The listener answers with the **same RESP**, kept by
   INIT digest for 60 s. An attacker who replays it gets a datagram it cannot
   open, sent to the address the INIT came from, smaller than what it sent.
2. **A timestamp not newer than the last one accepted for this leaf** is
   refused. The listener keeps, per leaf key, the greatest timestamp; leaves
   live hours, so the table is small. It is written to disk and **synced
   before** the listener spawns anything for the INIT, so a crash between the
   spawn and the write cannot let the same INIT start a second server. The
   refusal is a REJECT, "stale timestamp, last accepted T", sealed to the
   client like RESP (it comes after `mac1`, HPKE and the signature, so it
   tells a stranger nothing).
3. **A leaf the listener has never seen** is accepted only if its timestamp is
   within 5 minutes of the host's clock. This is the only place the two
   clocks must agree.
4. **The client re-stamps** on a stale-timestamp REJECT, and after three
   unanswered resends of the same bytes: a new INIT with a new timestamp and a
   new ephemeral key. This covers a listener restarted within 60 s of
   accepting (its RESP cache is in memory, so the real client's resend would
   now hit rule 2), two attaches from one client racing on one leaf, and a
   client clock stepped back.

What a replay cannot do: obtain a key (RESP is sealed to the client's
ephemeral key, which only the real client holds), or start a second server
(rule 2 is durable before the spawn); at most, within the 60 s of rule 1, it
makes the listener send the cached RESP again.

### Loss, resends, and the first message

- The client sends INIT, then the same bytes again every 1 s (posh's existing
  `MAX_RTO`), for at most 60 s, then gives up and falls back (§8). The
  measured option of sending INIT twice, 20 ms apart, is shown below. On a
  50 kbit link one INIT a second is about 18 % of the link per pending join,
  about 35 % with INIT sent twice.
- The listener keeps no timer and no state before INIT verifies. A lost RESP
  is recovered by the client's resend, answered from the RESP cache.
- Duplicates are harmless (rule 1); reordering cannot happen within one
  datagram.
- What goes in INIT: only what the host needs to decide. Not the session's
  first input, because the session's server does not exist until INIT
  verifies.

## 5. What a stranger can do to the listener

| attack | answer |
|---|---|
| port scan | silence. Without the right `mac1` (which needs the host's public key) nothing is answered, and nothing in a reply names posh |
| amplification (a spoofed source address) | A datagram shorter than a padded INIT (1150 B) or HELLO (1200 B) gets no reply of any kind, REJECT and COOKIE included, even with a valid `mac1` (which anyone can compute, the host key being public). RESP, COOKIE and REJECT are smaller than INIT. The HELLO of first contact may answer at most 3 times what it received from an address it has not seen a valid INIT from (QUIC's rule); the client pads HELLO to 1200 bytes |
| replay of INIT | §4, rules 1 to 3 |
| exhausting the host's CPU | each INIT that passes `mac1` costs one P-384 decapsulation and up to two P-384 signature checks: not measured; in pure Rust it may be a few milliseconds, and step 1 measures it. Above a rate (say 20 per second) the listener answers only INITs that carry a valid cookie (`mac2`), which costs the client one round trip and binds the work to a real return address. A token bucket per source address bounds the rest |
| a malformed certificate | HPKE is to a public key, so **anyone** can make an INIT that opens, and the leaf's DER is then parsed before anything has authenticated it. The X.509 parser is pre-authentication attack surface: it must be a memory-safe parser chosen for hostile input (in Rust, with no unsafe in the parse path), with a size bound before parsing, and fuzzed |
| exhausting the host's memory | no state before INIT verifies; the RESP cache and the timestamp table are bounded and keyed by verified leaves |
| a known host key, guessed `mac1` | `mac1` is a filter, not a secret: the host's public key is public. It stops scanners, not attackers; the cookie and the bucket stop those |

**Where it listens by default:** nowhere. The listener does not run until the
operator enables it on a host, and then it binds the addresses the operator
names. Whether "all interfaces, silent without `mac1`" is an acceptable
default is a question for the operator; the alternative is "the tailnet
interface only", which does not help a host reached without one.

## 6. Change of algorithms

- Every key, signature, digest and the KEM, KDF and AEAD in INIT carry a
  **compact markl tag**: a short binary code that stands for one markl-id
  format (`ssh_ecdsa_nistp384_pub`, `ecdsa_p384_sig`, a sha256 digest, an HPKE
  suite, ...). There is no suite number with a fixed meaning; each field names
  its own algorithm. The text markl-id is the canonical name, and the table
  from tags to markl-id formats lives in one place. (Whether markl already has
  a binary form is a question for piggy.)
- **P-256 to P-384:** already the assumption above. A listener that sees an
  unknown tag drops the INIT and, if `mac1` was valid, answers a small REJECT
  listing the tags it accepts, so the client can say why.
- **Post-quantum.** A hybrid KEM (DHKEM(P-384) with ML-KEM-768) makes the
  encapsulated key about 1.2 kB and the client's ephemeral key 1.2 kB:
  **INIT no longer fits one datagram.** The format carries a fragment index and
  count from the start, so INIT becomes two datagrams, each resent on its own;
  RESP likewise grows to two (the ML-KEM ciphertext is about 1.1 kB). The model
  measures this (`2x1150,2x1150`). Post-quantum signatures (ML-DSA-65, a
  3.3 kB signature) would add three datagrams to INIT; the leaf and
  intermediate are then fetched beforehand and named by digest. Whether the
  ephemeral share may use X25519, or must be P-384, is not settled (below).

## 7. What starts the session without sshd

- **Who runs the listener:** the user, as a systemd user service that lingers
  (so it runs without a login), `posh listen`. On macOS a launchd agent
  (`macOS gap (posh#214)`). One per user, one UDP port per user, recorded in
  the enrollment.
- **What it starts:** exactly what ssh starts today: `posh server agent`, with
  the same arguments, from the user's service manager's environment. The
  session's shell is a login shell (`$SHELL -l`) as today, so the user's
  profile is read.
- **What of sshd's login is missing:**

| sshd gives | under the listener |
|---|---|
| PAM account checks (expired or locked account, `access.conf`) | missing. The listener runs only for an account whose owner enabled it |
| PAM session (`pam_limits`, `pam_env`, `pam_systemd` login session, SELinux context) | missing. Limits come from the user service unit; the processes live in the user manager's cgroup, not a login session |
| utmp, wtmp, lastlog; `last` and `who` | missing. The listener writes one journal line per accepted and refused INIT: leaf digest, intermediate digest, source address, result |
| `authorized_keys` options (`from=`, `command=`) and `sshd_config` `Match` | missing. Name constraints on the intermediate are the nearest equivalent |
| the host administrator's control | the administrator can forbid lingering user services, or block the port |

## Design Q: QUIC with mutual certificates

The same trust (§3), carried by an existing, reviewed protocol: a QUIC
connection with TLS 1.3, the host presenting its host leaf and the client its
session leaf, both chains checked against the card root. On a QUIC stream the
client sends the request and the listener answers with the port and key; the
QUIC connection then closes and posh's own transport takes over.

```plantuml
@startuml
title Design Q: QUIC + TLS 1.3 with mutual certificates
participant "client" as C
participant "listener" as L
C -> L : Initial: ClientHello (padded to 1200 B)
L -> C : Initial + Handshake: ServerHello, certificate chain,\nCertificateRequest, CertificateVerify, Finished\n(about 3 datagrams with a P-384 chain)
C -> L : Handshake: client certificate chain, CertificateVerify,\nFinished; 1-RTT stream: request (about 2 datagrams)
L -> C : HANDSHAKE_DONE; stream: { port, key }
@enduml
```

- **Gives:** a protocol with a decade of review and libraries (rustls, quinn)
  that already handle X.509, mutual authentication, address validation, and a
  hybrid post-quantum key exchange (X25519MLKEM768).
- **Costs:** two round trips before the client has the port and key, and
  flights of three and two datagrams, each of which must arrive whole. Real
  QUIC also doubles its probe timeout after each loss (1, 2, 4 s ...), which
  the model does not; the model is kinder to Q than QUIC is. A large new
  dependency tree (quinn, rustls, a crypto provider) for a one-shot
  exchange. Its post-quantum hybrid uses X25519, which may conflict with the
  card root's P-384-only rule (below).

## Design N: standard Noise IK, the card chain as the identity

Added after circus/proud-hickory/ronald pointed out, before the operator
ruled, that §1 had dismissed Noise for the wrong reason. Identity and key
exchange are separate: the exchange can be standard Noise over X25519, while
the identity stays the P-384 session leaf under the card root, signed over
the Noise handshake hash and carried inside Noise's encrypted payload.

**The pattern is Noise IK, unmodified, and the leaf signs the client's
X25519 key, not the handshake.** This is the second version of N, after two
readings (below). The client makes a fresh X25519 key pair, kept only in the
endpoint's memory, for as long as its session leaf lives. The P-384 leaf
signs one short statement once: "this X25519 key, for posh, valid until T".
The leaf and the statement travel in the encrypted payload of Noise's first
message; Noise itself proves that the client holds the X25519 key (`ss`), and
the host checks that the key in the statement is the static key Noise has just
authenticated (`get_remote_static()`).

This is how libp2p binds its identity keys to Noise (checked in its
noise-libp2p specification, r5: the identity key signs
`"noise-libp2p-static-key:" || the Noise static key`, carried in the
handshake payload), with two differences: libp2p uses XX (three messages) and
dropped IK as not worth its complexity; posh needs IK's single round trip.

```plantuml
@startuml
title Design N: Noise_IK_25519_AESGCM_SHA256, the client's X25519 key signed by its P-384 leaf
participant "posh endpoint" as C
participant "listener" as L
note over C: knows the host's static X25519 key (bound by its host leaf);\nholds an X25519 key pair in memory, and the leaf's statement:\n"this X25519 key, for posh, until T", signed by the leaf
C -> L : msg1: e, es, s, ss + encrypted payload\n{ session leaf, intermediate digest, statement + its signature,\n  timestamp, request }\n+ type, index, mac1, mac2, padding (one datagram, 1150 B padded)
note over L: mac1, length, replay and role checks as in B;\nchain to a session CA key; statement signature;\nkey in the statement == Noise's remote static key
L -> C : msg2: e, ee, se + encrypted payload { port, key, listener time }\n(one datagram, about 120 B)
C -> L : posh UDP transport (unchanged)
@enduml
```

- **Checked against `snow`'s source** (`src/handshakestate.rs` on its main
  branch, read 2026-12-29): the initiator's `write_message(payload, ...)`
  writes the pattern's tokens and then encrypts the payload in one call, which
  is all IK's first message needs. After `read_message`, the responder's
  `get_remote_static()` returns the initiator's static key. Nothing reads the
  handshake hash in the middle of a message, so no state machine of posh's
  own is needed. (The same reading confirms the third reading's finding 2 on
  the earlier NK version: `e` is generated inside `write_message`, so `h`
  after `e` is not reachable through the normal API.)
- **The timestamp and request are bound by IK itself**: the payload is
  encrypted under keys that mix `es` and `ss`, so only the holder of the
  client's X25519 private key (or of the host's, see below) can produce it.
- **Size:** `e` 32 B, encrypted `s` 48 B, payload about 860 B (leaf 550,
  intermediate digest 34, statement about 60 and its signature 96, timestamp
  12, request 50, tag 16), and about 40 B of type, index, `mac1` and `mac2`:
  about 980 B, padded to 1150. msg2 is about 120 B. One datagram each way, the
  shape measured for B and the NK version (the same as B within variance), so
  it was not measured again.
- **What a thief of the host's static key can do: forge a first message to
  that host.** The Noise specification (§7.7) rates IK's first payload
  "sender authentication vulnerable to key-compromise impersonation": with
  the host's private key, `es` and `ss` can be computed for any claimed client
  key. The thief can take a recorded leaf and statement, put in a fresh
  timestamp and any request, and the listener accepts it. What the thief does
  **not** get is the session: msg2 is encrypted under `se`, which needs the
  real client's X25519 private key or the host's fresh ephemeral, so the thief
  never learns the port and key. B's signed INIT does not have even this
  much: there a thief of the host's key can read INITs but cannot forge one.
  So under N **nothing the listener does for a request may be harmful before
  the client has proved, with its first transport packet, that it read
  msg2**: starting the shell, or attaching to a session, waits for that
  packet, and an unattached `posh server agent` exits after its connect
  timeout. With that rule the forgery buys spawned processes that exit
  unused, bounded by the per-source bucket and the cookie.
- **On another host the thief gains nothing:** a first message to another
  host needs `ss` with that host's static key, so either that host's private
  key or the client's.
- **The client's X25519 key lives in posh's memory, not piggy's holder.** It
  is outside the holder's protection (RFC 0014's non-exportable keys), so a
  thief of the running client machine can read it from the endpoint's memory.
  That gives no more than the holder itself would: a login until the
  statement's `T`, which is never later than the leaf's expiry (hours), or
  until the intermediate is revoked. It is never written to disk (libp2p's
  specification asks the same of its Noise static keys).

- **Replay and identity hiding:** replay of a whole msg1 is met by B's four
  rules, unchanged. Identity hiding is as in B: the payload is under `es` and
  `ss`, so a later theft of the host's static key reveals recorded
  identities, not session keys (`ee` and `se` protect msg2).
- **What it gives:** B's single round trip and smaller datagrams, and a
  handshake that is a published, analysed pattern used through its library's
  ordinary API, in place of posh's own composition of HPKE, HKDF and a
  signature. What posh adds: the signed statement (libp2p's construction) and
  the replay rules. The security review still has to look at both, and at the
  KCI rule above; whether that review is smaller than B's is a judgement, not
  a measurement.
- **What it costs, with `snow` as it is (X25519):**
  - The host's static key is X25519, and the host leaf must bind it. An
    X.509 certificate for an X25519 key under a P-384 CA is standard
    (RFC 8410, key usage `keyAgreement`), so that is policy, not format.
  - The client's static and ephemeral keys are X25519. Ruling r-4106b7
    (2026-12-07) agrees to X25519 only inside the hybrid X25519MLKEM768.
  - **The operator's return removes both costs:** with P-384 added to `snow`
    in a small fork, every key of N is P-384 (next section).
  - **Post-quantum:** not in `snow`; done with the standard `psk` modifier
    and ML-KEM (next section).
- **Does it break?** The second reader's findings 1 to 14 apply to N exactly
  as to B (roles, durable replay state, fixed-length first message,
  pre-authentication parsing, the ssh race), and their answers carry over. A
  third reading of the NK version found six more, none fatal; its first two
  (what is signed, and `snow`'s fit) led to this IK version, which ronald
  proposed, see "A third reading, of Design N" and "A fourth reading". The
  IK version itself has not had an adversarial reading yet; it is owed before
  `experimental`.

### Noise on P-384, and post-quantum (the operator's return, 2026-12-29)

The operator sent the question back (ruling r-c7b546, 2026-12-29 15:11 UTC),
in his words: "check to see if Noise has a version that supports P-384, this
may have come out (and see if it supports PQC). we can consider forking noise
and adding that support ourselves. let's also examine if we could possibly
use XMPP as a bootstrap protocol". What was found, read on 2026-12-29:

| question | answer | how it was checked |
|---|---|---|
| question | answer | where it was read (2026-12-29) |
|---|---|---|
| does the Noise specification define P-384? | **not the specification itself:** revision 34 (the current one on noiseprotocol.org) names only 25519 and 448 as DH functions, and states the requirement on any DH function generically (§4.1: the Gap-DH problem must be unsolvable) | https://noiseprotocol.org/noise.html §4.1, §12 |
| **has a version with P-384 come out?** | **yes, as a working document, not a revision of the specification:** "MLKEM for Noise" (`NoiseMLKEM.md`) in the Noise project's own repository `noiseprotocol/noise_update` names **"P384" and "P521" as Noise DH functions**: RFC 6090 x-coordinate only, 48 and 66 bytes, invalid keys abort the handshake. The repository has 19 commits and no release; the document's dates could not be read today (GitHub's API timed out) | https://github.com/noiseprotocol/noise_update/blob/main/NoiseMLKEM.md |
| **does it support post-quantum?** | **yes, in the same document:** an `mlkem` modifier that replaces DH tokens with KEM tokens (`ekem`, `skem`), for ML-KEM-768 or ML-KEM-1024 (FIPS 203), alone or as a hybrid with a DH function written after it, e.g. `MLKEM768+P384`. IK becomes `IKnoss+mlkem` (`-> e, skem, s` then `<- ekem, skem`). Its acknowledgements name post-quantum WireGuard and PQNoise | the same document |
| does a Noise library implement P-384? | **not `snow`.** Its latest release, 0.10.3, has 25519 and P-256 (`use-p256`, SEC1 uncompressed, 65 bytes); Curve448 resolves to nothing. Its unreleased main branch adds **P-521**, whose code cites `NoiseMLKEM.md` for the x-only encoding. **P-384 is in neither** | `snow` main: `src/params/mod.rs`, `src/resolvers/default.rs`; the 0.10.3 release as posh copied it (`third_party/snow`) |
| does `snow` implement the `mlkem` modifier? | **no.** Main's handshake modifiers are `psk` and `fallback`. The 0.10.3 release also has `hfs` (Kyber1024 through pqcrypto, after the Noise HFS draft), which main no longer has. Neither has the `mlkem` modifier | `snow` main `src/params/patterns.rs`; 0.10.3 `src/params/patterns.rs` |
| does `snow`'s DH plug in? | **yes, at the resolver:** `CryptoResolver::resolve_dh` returns a boxed `Dh` (the trait each curve implements). But the curve is chosen by name through a closed enum `DHChoice`, so a new curve needs a change to `snow`, not only a resolver outside it | `snow` `src/resolvers/default.rs`, `src/params/mod.rs` |

**A fork of `snow` for P-384 is small, and at a stable edge.** `snow`'s P-521
support on its main branch (the closest neighbour, same document, same
encoding rules) is a struct with `Dh` implemented over the RustCrypto `p521`
crate, about 90 lines, a known-answer test and an invalid-key test of about
70 lines, a `DHChoice` variant, one line in its parser and a cargo feature.
P-384 is the same with the `p384` crate and 48 bytes, on top of the 0.10.3
release. The handshake code does not change. Following the operator's word
(2026-12-29), the change is not offered to `snow`'s authors; posh keeps it
(posh#286, `third_party/snow/POSH.md`). The protocol name is
`Noise_IK_P384_AESGCM_SHA512`.

**What the fork does to "a studied protocol".** The pattern, its tokens and
its key schedule are unchanged; only the group changes. The specification
asks the same of every DH function (Gap-DH hard, invalid keys handled), and
the Noise project's own working document now names P-384 as one. Whether
published analyses of Noise patterns cover P-384 specifically was not
checked; the review of step 1 should say.

With P-384, **Design N needs no X25519 anywhere**: the host's and the
client's static keys and both ephemeral keys are P-384, the P-384-only rule
holds, and the host leaf binds a P-384 key like every other leaf. The rest of
Design N (IK, the signed-key statement, the KCI rule) is unchanged. A P-384
key is 48 bytes in this encoding, so msg1 is about 1010 B before padding: one
datagram.

**Post-quantum: two ways, measured below.**

- **The Noise project's own way, `IKnoss+mlkem` with `MLKEM768+P384`.**
  Standard in that working document, but not implemented in `snow`, and
  large: the hybrid keys are 1232 B and the ciphertexts 1136 B, so msg1 is
  about 4.5 kB (four datagrams) and msg2 about 2.4 kB (three). Every one of
  the seven must arrive. Its static keys are KEM keys, so the client's
  authentication becomes implicit (the host encapsulates to the client's
  static key in msg2) and the signed-key statement binds a KEM key.
- **A pre-shared key from ML-KEM, `IKpsk2`.** Noise's standard `psk`
  modifier mixes a 32-byte key into the handshake, and `snow` implements it.
  WireGuard's handshake is `Noise_IKpsk2_25519_ChaChaPoly_BLAKE2s`, and its
  protocol page offers the pre-shared key "for, say, post-quantum
  resistance" (https://www.wireguard.com/protocol/, read 2026-12-29). The same
  page makes the responder wait for the initiator's first transport packet
  before using the keys: the rule Design N already sets against KCI.
  posh can feed it a post-quantum secret in the same round trip:

1. The host also has an ML-KEM-768 key pair; its public key (1184 B) is in
   the host's enrollment record beside its host leaf.
2. The client encapsulates to it: a ciphertext (1088 B) and a 32-byte
   secret. The ciphertext travels with msg1; the secret becomes the PSK.
3. The host decapsulates, sets the same PSK, and writes msg2. `psk2` mixes it
   before msg2's payload is encrypted, so the port, the key and every
   transport key depend on the post-quantum secret.

  This uses `snow`'s ordinary API (`set_psk` may be called between
  messages). It protects confidentiality against "record now, decrypt
  later"; authentication stays classical (P-384), which a future quantum
  computer cannot use against a handshake already finished. msg1 grows to two
  datagrams and msg2 stays one (`2x1150,1x200`). It is posh's own use of a
  standard modifier, not a pattern the Noise project has named, so the review
  must look at it.

## Design C: the first message through chat (XMPP)

The operator asked to examine XMPP as the bootstrap (r-c7b546), which brings
it into scope; the groomed text had it as a comparison only. The best shape
found carries **Design N's own two messages inside chat messages**: the same
Noise IK msg1 and msg2, sealed end to end with the card chain, so the chat
servers relay bytes they can neither read nor forge.

```plantuml
@startuml
title Design C: the start request through an XMPP server that both sides are already connected to
participant "posh endpoint\n(client machine)" as C
participant "chat server" as X
participant "host agent\n(connected to chat)" as H
participant "posh server agent" as S
note over C, H: both keep a TCP (TLS) connection to the chat server open;\nthe client's leg is the bad link, the host's is assumed good
C -> X : message stanza to the host agent's address:\nthe same signed request as B or N (leaf, statement, timestamp, request),\nencrypted end to end to the host's key
X -> H : relayed
H -> S : spawn
H -> X : reply: { port, key }, encrypted to the client
X -> C : relayed
C -> S : posh UDP transport (unchanged)
@enduml
```

- **Round trips on a connection already open:** one, on the client's link
  (the stanza up, the reply down), plus the chat server's hop to the host and
  back, which is on the host's link, assumed good. No TCP or TLS start, no
  XMPP login.
- **Who must be trusted:** the chat servers only for delivery and for
  metadata (they see which account asks which host's agent, and when). They
  cannot log in or read the key: msg1 and msg2 are Noise IK messages sealed
  with the card chain, exactly as over UDP, and the host checks them the same
  way. A chat account alone grants nothing; the chat login is not part of the
  trust.
- **A client with no chat connection** (after a roam, a sleep, a reboot) must
  make one first: TCP, TLS, the XMPP stream and its login, several round
  trips, measured below as the cold case. Or it sends the same msg1 over UDP
  to the listener, where the host runs one (the replay rules make sending
  the same msg1 both ways harmless).
- **What it gives:** the host needs **no listening port for the bootstrap**:
  its agent dials out to the chat server, so a host behind a firewall that
  allows outbound TCP can still be started. (The posh session itself still
  needs the host's UDP port to be reachable, as today; so this helps only
  where that port is reachable but a listener is not wanted, or together with
  a later NAT traversal.) There is no stranger-facing listener at all, so §5
  mostly disappears.
- **What it costs:**
  - Both legs are TCP, and the client's leg is the bad link. Over a chat
    connection that is **already up**, one request and reply is one TCP round
    trip, with TCP's resends; measured below.
  - When the chat connection is **not** up (after a roam, a sleep, a
    reboot), it must be made again: TCP, TLS, the XMPP stream and
    authentication, about five round trips before the request, which is the
    same kind of cost as ssh's. Measured below, modelled as a new TCP
    connection and five round trips.
  - An agent on every host, connected to chat, that can start posh: that is
    not posh's code. It belongs to the chat and host repositories (troupe),
    and posh would only send the request and read the reply.
  - The chat server becomes part of every start: if it is down, starts fall
    back to the UDP listener or ssh.

## Measurements of the model

`just explore-handshake-model RTT LOSS RATE FLIGHTS TRIALS DUP` on the
emulated link of ADR 0010 (a private network namespace, netem on its own
loopback, one queue shared by both directions). The model
(`scripts/explore-handshake-model.rs`, built into a temporary directory,
never shipped) carries no cryptography: it sends datagrams of the sizes of
each design's flights and resends the client's flight whole every second
until the host's answer is complete. 30 trials per row. The join column is
the handshake alone, up to the moment the client holds the port and key.

Measured 2026-12-29, 30 trials per row unless the row says otherwise, rate
50 kbit; no failure in any datagram row (the model gives up after 60 s; Q
and the `mlkem` row at 2 s / 50 % after 120 s).

| design (flights) | 500 ms / 10 % | 1 s / 30 % | 2 s / 50 % |
|---|---|---|---|
| B, one round trip (`1x1000,1x300`) | median 0.7 s, p90 1.7 s | median 2.2 s, p90 4.3 s, max 7.4 s | median 3.3 s, p90 11.4 s |
| N, Noise (`1x900,1x150`; measured as the NK version, the IK version has the same shape) | median 0.7 s, p90 1.7 s | median 2.2 s, p90 4.3 s, max 6.3 s | median 4.2 s, p90 7.4 s, max 17.6 s |
| B, INIT sent twice (`dup` 2) | — | — | median 3.2 s, p90 5.4 s, max 7.4 s |
| B under load, with the cookie (`1x1000,1x80,1x1000,1x300`) | — | median 4.5 s, p90 6.5 s | — |
| B, post-quantum hybrid (`2x1150,2x1150`) | median 1.7 s, p90 2.3 s | median 2.8 s, p90 4.6 s | median 6.5 s, p90 9.7 s |
| N post-quantum with `IKpsk2` and ML-KEM-768 (`2x1150,1x200`) | median 0.9 s, p90 1.9 s | median 2.2 s, p90 3.5 s, max 7.4 s | median 5.5 s, p90 8.4 s, max 16.8 s |
| N post-quantum with the Noise project's `IKnoss+mlkem`, `MLKEM768+P384` (`4x1150,3x800`), resent every 3 s | median 2.5 s, p90 4.5 s, max 7.3 s | median 7.4 s, p90 10.7 s, max 13.7 s | median 5.9 s, p90 8.5 s, max 15.0 s (resent every 1 s) |
| Q, QUIC-shaped (`1x1200,3x1100,2x1000,1x100`) | median 2.4 s, p90 3.4 s | median 5.9 s, p90 9.7 s | median 11.9 s, p90 16.0 s, max 28.1 s |
| C, chat already connected: one TCP round trip of 1200 B and 600 B (`tcp:1:1200:600`) | median 0.8 s, p90 1.9 s | median 1.3 s, p90 6.8 s, max 15.5 s | median 7.2 s, p90 37.5 s, max 57.9 s |
| C, chat connection made again: a new TCP connection and five round trips (`tcp:5:500:1500:cold`) | median 6.2 s, p90 9.2 s | median 24.2 s, max 102.8 s (11 trials, the run stopped early) | none within 120 s, 3 of 3 trials (the run stopped early) |
| ssh's leg today (ADR 0010) | 10.5 s | 29.8 s | does not finish |

**The join, estimated.** The handshake only replaces the ssh leg; posh's own
transport still has to start after it. ADR 0010's `stub` rows measure that
part (ssh replaced by a local command) at 1 s and 2 s; at 500 ms the figure is
the time after ssh in the real-ssh run. Adding them gives a rough estimate,
not a measurement: each ADR 0010 figure is a single run, so this adds a
30-trial median to one sample; the 2 s / 50 % stub ran with
`POSH_CONNECT_TMOUT=0`; and the listener's local spawn of `posh server agent`
is not counted. The handshake numbers themselves are comparable to ADR 0010's,
since both recipes shape the link the same way.

| | 500 ms / 10 % | 1 s / 30 % | 2 s / 50 % |
|---|---|---|---|
| today, real ssh (measured) | 11.9 s | 32.4 s | none within 600 s |
| B (handshake + stub tail) | about 0.7 + 1.3 = 2 s | about 2.2 + 4.3 = 6.5 s | about 3.3 + 11.5 = 15 s |
| Q (handshake + stub tail) | about 2.4 + 1.3 = 4 s | about 5.9 + 4.3 = 10 s | about 11.9 + 11.5 = 23 s |

### Reading the numbers

- **Both designs remove the failure.** At 2 s / 50 % ssh never connects; every
  trial of every modelled design finished. That alone is the operator's
  problem solved, whichever design is chosen.
- **C is good only while the chat connection is up, and only on the milder
  links.** Over a connection already open, one TCP round trip is as fast as B
  at the median (0.8 s, 1.3 s), but TCP's doubling resend timer gives it a
  long tail: at 2 s / 50 % the median is 7.2 s and one start in ten takes
  over 37 s, against B's 3.3 s and 11.4 s. When the connection must be made
  again it costs about what ssh costs (medians of 6.2 s and 24.2 s against
  ssh's 10.5 s and 29.8 s, and no join within 120 s at 2 s / 50 %, where ssh
  does not finish either), because it is the same
  kind of exchange: several TCP round trips. The model leaves out the
  chat server's own hop to the host (assumed good) and XMPP's framing; it
  models the reconnection as five round trips, an estimate for TLS 1.3, the
  XMPP stream and SASL authentication, not a measurement of a real server.
- **Post-quantum costs little with `IKpsk2`, much with `mlkem`.** The PSK
  way adds one datagram to msg1 and stays close to N. The `mlkem` way's seven
  datagrams of 4.5 kB and 2.4 kB fill a 50 kbit link: resent whole every
  second, at 500 ms and 1 s they kept the link full, five trials joined and
  then none did (those runs were stopped and repeated with a 3 s resend; the
  row shows the repeat). So the `mlkem` way needs paced resends of only the
  missing datagrams, and is still three times N's median at 1 s / 30 %. The
  2 s / 50 % row, at a 1 s resend, is not comparable with its neighbours.
- **B and N are the same on the link.** Both are one datagram each way, and
  every datagram is well under the link's MTU; the 2 s / 50 % medians (3.3 s
  and 4.2 s) differ by less than one resend, which is run-to-run variance at
  30 trials, not a property of either. The choice between them is not a
  speed choice.
- **B (and N) are about twice as fast as Q at every point,** and its tail is much
  shorter. The reason is the count of datagrams that must all arrive: B needs
  one each way, Q needs a flight of three and then a flight of two. At 50 %
  loss a three-datagram flight arrives whole one time in eight.
- **The model probably flatters Q.** Real QUIC doubles its probe timeout
  after each loss; the model resends every second. Q's real numbers are
  expected to be worse, especially in the tail; not measured.
- **Sending INIT twice** (20 ms apart) halves B's tail at 50 % loss
  (p90 11.4 s to 5.4 s) for one extra kilobyte per join. The two copies are
  lost together more often than independent loss would predict, since netem
  drops on one shared queue; even so, it is worth having. Recommended for
  step 1 only when the endpoint has seen loss on the path; otherwise one copy.
- **The cookie round trip doubles B's time** (2.2 s to 4.5 s at 1 s / 30 %).
  It is used only above a rate of INITs, so a join under attack is slower,
  not refused.
- **Post-quantum costs one extra datagram each way,** about 0.5 to 3 s. It
  stays well inside ssh's time.
- **What the model does not show:** the CPU cost of the cryptography (not
  measured, to be measured in step 1); loss that is
  not random (bursts, a dead path); the real QUIC stack. The netem queue is
  shared by both directions, as in ADR 0010.

## 8. Falling back

- **ssh stays** the way in for hosts and clients without a listener, for
  enrollment, and as the fallback. Nothing in ADR 0010's option A is undone.
- **When the endpoint uses the listener:** when it has an enrollment record
  for the host and a valid session leaf. Otherwise it uses ssh as today.
- **When the listener does not answer:** the endpoint starts the ssh bootstrap
  in parallel and takes whichever finishes first (as "happy eyeballs" races
  addresses). It does not wait out the 60 s. The race must not start too
  early: the model's p90 is 4.3 s at 1 s / 30 % and 11.4 s at 2 s / 50 %, so a
  fixed 5 s would start ssh on most joins on exactly the links this is for,
  where ssh competes for the same 50 kbit and may raise an agent or card
  prompt. The race starts after max(5 s, 8 × the endpoint's last smoothed
  RTT to the host), and not at all when the endpoint's last loss estimate on
  that path is above 20 % (there ssh would not finish anyway); the endpoint
  then says that it is still trying and that ssh can be forced.
- **When papi cannot be fetched:** nothing changes at join time; both sides use
  their cached root. When the cached root passes its `not-after` and cannot be
  refreshed, the listener refuses every INIT (fail closed, as papi §16.3
  requires of a holder) and the client falls back to ssh. The refusal says
  which, in one REJECT.
- **When a clock is wrong:** the host's clock decides certificate validity and
  the 5-minute window for an unseen leaf. A client clock that is off only
  matters for a leaf's first use, and the REJECT carries the listener's time so
  the client can say "your clock is 9 minutes behind". A host clock that is
  wrong fails every INIT; the client falls back to ssh and says why.
- **When the card is away:** joins work until the holder's intermediate
  expires; then the holder cannot issue leaves and the endpoint uses ssh.

## 9. The smallest first step

**Design B, step 1:**

1. `posh listen` (a user service): opens one UDP port, answers INIT as in §4
   with P-384 only, spawns `posh server agent`, returns its port and key in
   RESP. No COOKIE yet: a token bucket per source address, applied after
   `mac1` and the length check, instead. A global limit by count alone would
   let a spoofer lock the operator out; the per-source bucket narrows that but
   does not close it (a spoofer can spread over many addresses). This is a
   known denial-of-service gap of step 1, closed by the cookie in step 2.
2. `posh listen enroll HOST` (on the client, over ssh): generates the host's
   static key, has the card issue its host leaf, copies the leaf and port into
   the client's cache. The card root is configured on the listener by hand
   from the papi signer file until papi#136 settles how hosts trust it.
3. The endpoint: if enrolled and holding a leaf, the handshake instead of the
   ssh bootstrap, with ssh raced as §8 says.

The same three parts make Design N's step 1, with Noise IK on P-384 (a fork
of the `snow` crate that adds a `P384` resolver; the fork is step 1's first
task, with the test vectors of the existing curves as its pattern)
in place of HPKE, and one rule more: no shell starts and no session is
attached before the client's first transport packet (§ Design N, KCI).

**What step 1 waits for.** Two things do not exist yet: a piggy profile for
host leaves (the session hierarchy cannot issue them), and a way for the root
to say which CA key signs which role (§3 "Roles"). What can be built and
tested before them: the listener, the handshake, the replay rules and the
endpoint's switch, with test keys and the two CA key sets configured by hand,
inside the emulated link. **Use on a real host waits for both.**

**Size, guessed, not measured:** about 1500 to 2500 lines of Rust, plus
dependencies for P-384, HPKE and X.509 parsing (whether an existing HPKE crate
supports DHKEM(P-384) is to be checked). Ten to twenty worker hours, and a
security review.

**What would show it is not worth it:**

- If ADR 0010's option A (a lingering endpoint, posh#211 fixed) already makes
  nearly every join of the operator a warm one, measured from the join-phase
  log on the operator's real link, the cold join it speeds up is rare.
- If the handshake model plus posh's own part (the `stub` rows) is not clearly
  faster than option A's first join on the operator's real link.
- If the security review finds a problem in the construction that a reviewed
  protocol (Design Q) does not have.

## Comparison

| | A: ssh, rarely (ADR 0010) | B: posh handshake | N: Noise IK + card identity | Q: QUIC + mutual TLS | C: through chat (XMPP) |
|---|---|---|---|---|---|
| ssh needed | first join after a reboot | enrollment only | enrollment only | enrollment only | enrollment only |
| card needed per join | ssh's own rules | no (holder, weekly tap) | no (holder, weekly tap) | no (holder, weekly tap) | no (holder, weekly tap) |
| round trips to the key | ssh's: many, over TCP | 1 | 1 | 2 | 1 over TCP if chat is up; about 6 if not |
| datagrams that must all arrive | — | 1 each way | 1 each way | 1, then 3, then 2, then 1 | — (TCP) |
| key exchange | ssh's | P-384 | P-384 in a fork of `snow` (X25519 without it) | X25519 (hybrid with ML-KEM in the libraries) | as B or N, end to end inside the chat message |
| reviewed construction | yes (ssh) | standard parts, posh's composition: needs review | a published pattern through its library's normal API, plus libp2p's signed-key statement: needs review; first message open to KCI by a thief of that host's key | yes | as B or N, plus the chat path |
| new dependencies | none | P-384, HPKE, X.509 parsing | a `snow` fork, P-384 signatures, X.509 parsing | quinn, rustls, a crypto provider | an XMPP client in the endpoint; an agent on every host (not posh's) |
| posh owns authentication | no | yes | yes | yes (with a reviewed protocol) | yes |
| post-quantum later | ssh's | hybrid HPKE suite: 2 datagrams each way | `IKpsk2` with ML-KEM-768: msg1 becomes 2 datagrams | in the libraries | as B or N |
| a stranger sees | sshd's banner | silence | silence | a QUIC endpoint | nothing: the host does not listen for the start |

## What other repositories must provide

These are named here and belong to their repositories; posh changes none of
them.

- **piggy:** a host leaf profile (`serverAuth`) under a root that may issue
  server leaves (the session hierarchy cannot); whether a session leaf may be
  for a key on the client machine and what its key usage is; **whether the
  holder's intermediate key is ever on disk** (§2); whether markl has a binary
  form for the wire; a withdrawal act for an intermediate.
- **papi:** how hosts come to trust the signed root (papi#136); **which root
  key signs which role** (session CA or host CA, §3 "Roles"); optionally host
  leaves beside the root (no ssh at enrollment); a revocation list beside the
  root.

## Questions for the operator

**Ruled 2026-12-29 15:45 UTC (r-d86bbf), option 1**, in his words:
"Noise, the published handshake that WireGuard is built on, with the cards'
P-384 keys. posh keeps its own small copy of the Rust library, because that
library lacks P-384. and let's mark a held issue to track upstream for when
p-384 and PQC properly lands, plus other issues since we've soft-forked, and
file an issue on troupe for its prosody replacement to explore using noise
for the initial handshake instead".

So questions 1 to 3 are answered: Design N on P-384, posh carries the fork,
and its first step is filed to be built (posh#285, on the fork of posh#286).
posh#287 holds the tracking of upstream Noise and `snow`, and troupe#123 the
exploration for troupe. Questions 4 to 6 (post-quantum, the intermediate's
lifetime, default listening) are not ruled; they are settled when step 1
reaches them. Before the ruling the operator sent the question back twice:
r-c7b546 (the Noise, P-384 and XMPP findings below) and r-bb8b89 (full names
instead of letters in the question).

The questions as they were asked follow.

After the operator's return (r-c7b546) the X25519 question is no longer in
the way: Noise can run on P-384 in a small fork of `snow`.

1. **Which design:** N on P-384 (Noise IK in a fork of `snow` that adds
   P-384), B, Q, C (through chat), or neither for now (ADR 0010's option A
   first).
2. **May posh carry that fork** (a NIST curve beside the P-256 that `snow`
   0.10.3 has, and the P-521 on its main branch)? Or, instead, allow X25519
   on its own and use `snow` unchanged? (Ruled: posh carries it, and does
   not offer it to `snow`'s authors.)
3. **Whether to build the chosen design's first step** now (testable with
   test keys; real use waits for piggy and papi), or after option A is
   measured.
4. **Post-quantum now or later, and which way:** `IKpsk2` with ML-KEM-768
   (msg1 two datagrams, close to N's times) or the Noise project's
   `IKnoss+mlkem` (seven datagrams, about three times N's median at
   1 s / 30 %); in step 1 or after it.
5. **Intermediate lifetime:** seven days (a thief of a running laptop keeps
   access up to a week, unless revoked) or one day (a card tap a day).
6. **Default listening:** all interfaces, silent without `mac1`; or only
   interfaces the operator names per host.

**Recommendation (2026-12-29, after the operator's return):** Design N on
P-384, its first step now, post-quantum (`IKpsk2`) as step 2. It keeps
P-384 only, uses a studied handshake through its library's ordinary API,
follows the curve encoding the Noise project's own working document gives
P-384, and the fork is one `Dh` implementation of the shape `snow`'s main
branch has for P-521. B stays the fallback if the fork turns out larger than that.
C carries the same two messages and is worth building second, for hosts that
must not listen, not first, because its cold path costs what ssh costs.

## Second reading

An adversarial reading by a second posh session (posh/kind-pine, the author
of ADR 0010), 2026-12-29, of commit `7073b211`. Fourteen findings; each is
answered in this record as it now stands.

| # | severity | finding | answer |
|---|---|---|---|
| 1 | high | Host leaves and session intermediates chain to keys in the same root, so a host leaf and key stolen from one host could sign an INIT and log in as the user on every other host (and a session leaf could pose as a host). | Accepted. §3 "Roles": each side requires the right EKU and a CA key marked for that role; the root must say which key signs which role (a papi or piggy change). §2 now says a compromised host is out of scope for itself only. |
| 2 | high | Across a listener restart: (a) a crash after the spawn and before the timestamp reaches disk lets the same INIT start a second server; (b) a restart within 60 s turns the real client's resends into stale timestamps and loses the join for a minute. "Start anything new: never" was false under (a). | Accepted. §4 rule 2: the timestamp is synced to disk before any spawn. Rule 4: the client re-stamps after three unanswered resends. The claim is corrected. |
| 3 | medium | Two attaches sharing one leaf, or a clock stepped back, race on rule 2 and are dropped silently. | Accepted. A sealed REJECT "stale timestamp, last accepted T", and the client re-stamps on it (rules 2 and 4). |
| 4 | medium | A short datagram with a valid `mac1` (anyone can compute it) could draw a REJECT or COOKIE larger than itself. | Accepted. INIT is padded to a fixed 1150 B and anything shorter gets no reply of any kind (§4, §5). |
| 5 | medium | "Well under a millisecond" was a guess; and since HPKE is to a public key, the leaf's DER is parsed before authentication. | Accepted. The cost is marked unmeasured, to be measured in step 1; a §5 row names the X.509 parser as pre-authentication attack surface, with its requirements. |
| 6 | medium | The leaf and request are sealed only under the ephemeral-static secret, so a later theft of the host key reveals recorded identities. | Accepted. Stated in §2's table (Noise IK has the same property). The session key stays protected by the ephemeral-ephemeral secret. |
| 7 | medium | A fixed 5 s ssh race starts ssh on most joins on the bad links (model p90 4.3 s and 11.4 s). | Accepted. §8: the race waits max(5 s, 8 × smoothed RTT) and is skipped when the path's loss is above 20 %. |
| 8 | medium | The powered-off thief: the question is the holder's intermediate key, not the leaf's. | Accepted. §1 and §2 now say so and leave it open; the question is listed for piggy. |
| 9 | medium | The 500 ms "stub" figure was not a stub row; ADR 0010 rows are single runs; the 2 s / 50 % stub used `POSH_CONNECT_TMOUT=0`; posh#284 will shrink the tails. | Accepted. The problem table and "The join, estimated" now say all four. The handshake numbers stand (the same link shaping). |
| 10 | medium | No refresh interval for the root and revocation list, so revocation had no bound; `posh listen deny` by hand needs ssh on the bad link. | Accepted. A proposed 15-minute refresh (the operator's to change); the by-hand path is called a stopgap for good links. |
| 11 | low | An account field in the request can disagree with the listener's one account. | Accepted. Dropped. |
| 12 | low | Bandwidth of resends on 50 kbit. | Accepted. About 18 % of the link per pending join, 35 % with INIT twice (§4). |
| 13 | low | "Q is worse than modelled" is unmeasured. | Accepted. Now "expected", "not measured". |
| 14 | low | A fixed global rate limit in step 1 lets a spoofer lock the operator out. | Accepted. A per-source bucket after `mac1` and the length check, and the remaining gap is named as a known denial-of-service gap of step 1. |

The reader found the key schedule sound for host authentication and for the
forward secrecy of RESP, provided both ephemeral keys are erased after use;
the HPKE mode and exporter use were not reviewed in detail. That remains for
the security review that `experimental` requires.

### A later reading, before the ruling

circus/proud-hickory/ronald (2026-12-29, at `f35db8f8`) found that one design
was missing: standard Noise with X25519 for the exchange and the P-384 card
chain as the identity. Accepted: it became Design N (first as Noise NK,
because the card root cannot certify an X25519 client key; then as Noise IK
after the fourth reading), measured in
the model, and the X25519 question moved to the front of the operator's
questions, since it decides between N and B. Also accepted: §9 now says what
step 1 waits for (a piggy host leaf profile and the root's role marking) and
what can be built before them; and a leftover "well under a millisecond" was
removed.

### A third reading, of Design N

posh/kind-pine (2026-12-29, at `0b614c18`), six findings, none fatal:

| # | severity | finding | answer |
|---|---|---|---|
| 1 | medium-high | Signed over `h` alone, the timestamp and request are protected only by the AEAD under `es`; a later theft of the host's static key lets a recorded msg1 be re-stamped and re-used for a fresh login with any request. | Accepted. The leaf signs `h` and a hash of the rest of the payload. B already signs every field, so it has no such gap. |
| 2 | medium | `snow` may not expose `h` after `e` and before the payload, so "what posh adds is small" was a guess. | Accepted. Marked unchecked, with the three ways out; it must be checked before N is chosen over B. |
| 3 | medium | Harvest now, decrypt later: the handshake carries the transport key itself, so a future quantum computer reveals recorded sessions, not only identities. | Accepted. A row in §2 for B and N alike. |
| 4 | low | An X.509 certificate for an X25519 key under a P-384 CA is standard (RFC 8410). | Accepted; the question is policy only. |
| 5 | low | "A smaller review" is a guess. | Accepted; now said so. |
| 6 | — | N and B differ only by variance on the model. | Agreed. |

### A fourth reading: Design N as Noise IK

circus/proud-hickory/ronald (2026-12-29, at `12bb2f3c`) proposed that both
reasons against N could be avoided: let the leaf sign the client's X25519 key,
as libp2p does, and use Noise IK unchanged. Checked and accepted, and Design N
is now that:

| ronald's check | result |
|---|---|
| a library does IK with a payload in msg1 through its normal API, and gives the host the sender's static key | yes: `snow`'s `write_message` and `get_remote_static()`, read in its source |
| it still fits 1150 B | yes, about 980 B before padding |
| what a thief of the host's key can do | forge a first message to that host (IK's known KCI property, Noise §7.7), but not read msg2 or get the session; so a request may do nothing harmful until the first transport packet proves the client read msg2. Nothing on another host |
| the X25519 key in posh's memory | no more than a thief of the running client already has, bounded by the leaf's lifetime; never on disk |
| libp2p does this | yes, in its noise-libp2p specification r5, with XX rather than IK |

With this, N needs no state machine of posh's own, and the recommendation is
N, if the operator allows X25519 on its own (r-4106b7 accepts it only inside a
hybrid).

### A fifth reading: posh's copy of snow (posh#286)

posh/kind-pine read the P-384 change to `snow` (commits `1ac439ac`,
`e8599d01`, `f9c4d632`) on 2026-12-29, without running it:

1. **The gate's clippy covers upstream code** now that `snow` is a workspace
   member, with its pedantic lints made errors by `-D warnings`. One run of
   `clippy -p snow` confirmed it (upstream's own tests fail), so the gate's
   clippy now runs `--workspace --exclude snow`; `snow`'s tests still run.
2. **Build closure:** `snow`'s dev and build dependencies and its test
   vectors enter the lock and the hermetic build, and its tests run in every
   gate (at opt-level 0: its own test profile is ignored in a member).
3. **Feature unification** gives posh's binary `snow`'s default curves too;
   "P-384 only" is held by the protocol name. Recorded in
   `third_party/snow/POSH.md`.
4. **The name P384 with x-only keys** could clash with a later upstream P384
   of another encoding. Both the Noise working document and `snow` main's
   P-521 use x-only; recorded in `POSH.md`, and posh#287 checks it.
5. **Decode:** nothing accepted that should not be (wrong length, x ≥ p, off
   the curve; the identity has no x-only form; cofactor 1).
6. **`generate`** never yields a bad scalar; `set` panics on one, as
   upstream's `P256` does, so posh must check a loaded host key first.
7. **The `HandshakeState::dh` line** changes no other curve; it is the only
   call site (checked: `rg '\.dh\('`).
8. **Zeroization:** no DH type wipes its private key when dropped, which
   Design N's forward secrecy assumes. posh#285 must erase the ephemerals.
9. The first commit also carries the `update-snow` recipe and conformist's
   exclude, not upstream code only.
10. The supply-chain check would catch a second, published `snow`.

## References

- ADR 0010 (posh over a very lossy link), posh#282, posh#250, posh#211.
- posh#146 (the first sketch of a card-derived one-round-trip handshake),
  folded in here; posh#145 (key update).
- RFC 0011 (multiplexed datagram channels), FDR 0014 (the mux endpoint),
  `docs/plans/2026-07-28-connection-mux-endpoint-design.md`.
- papi RFC 0001: §1.2, §5.4, §10, §16, §17.
- piggy-ca(1) (the session hierarchy, server leaves), piggy RFC 0013 and
  RFC 0016 (signed acts), RFC 0014 (minted keys), piggy-piv-slots(7).
- RFC 9180 (HPKE), the Noise Protocol Framework (IK), WireGuard (Donenfeld,
  NDSS 2017), RFC 9000 and RFC 9001 (QUIC), RFC 9147 (DTLS 1.3).
- Read on 2026-12-29 for the operator's return:
  - The Noise Protocol Framework, revision 34: https://noiseprotocol.org/noise.html
  - "MLKEM for Noise", the Noise project's working document (no release;
    its dates were not read): https://github.com/noiseprotocol/noise_update/blob/main/NoiseMLKEM.md
  - `snow` (Rust), main branch: https://github.com/mcginty/snow
    (`src/params/mod.rs`, `src/params/patterns.rs`, `src/resolvers/default.rs`,
    `src/handshakestate.rs`, `Cargo.toml`); and its latest release, 0.10.3,
    from crates.io (https://static.crates.io/crates/snow/snow-0.10.3.crate,
    copied unchanged into `third_party/snow` with its checksum). The two
    differ: main has P-521 and no `hfs`, 0.10.3 the reverse.
  - libp2p's Noise specification: https://github.com/libp2p/specs/blob/master/noise/README.md
  - WireGuard's protocol page: https://www.wireguard.com/protocol/
- Not read, so not relied on: PQNoise (the paper), Rosenpass, and the Noise
  "hybrid forward secrecy" extension. The record names them only as
  background.
