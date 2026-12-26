---
status: proposed
date: 2026-12-26
promotion-criteria: "DESIGN ONLY (posh#269, part 2). Nothing here is built.
  To `experimental`: the commit that lands the first named endpoint, after
  FDR 0024 is built (posh#272) and after the operator has ruled on 'Open
  questions for the operator'."
---

# Named sinks and sources (`posh sink write`, `posh sink read`)

## Problem Statement

FDR 0024 lets a program on a remote host put text on the operator's
pasteboard, or read it, after the operator says yes in a prompt. The
pasteboard is only a stop on the way. The text usually goes somewhere next: a
comment on a work item, a message to an agent session, a chat message to a
person. Today the operator carries it there by hand, by copy and paste.

This record gives the same read and write shape to **named endpoints**. The
remote program names where the content should go. The operator's own machine
asks the operator, and then delivers it with credentials that never leave
that machine.

**Nothing here is built.** It builds on FDR 0024 and RFC 0018 and changes
neither one's rules. Read FDR 0024 first; its words (local machine, remote
host, viewport, mux endpoint, sink endpoint) are used here unchanged.

### User story

*As the operator, a remote program can send a piece of content to a named
endpoint through the same mechanism (a setlist item, a clown session, an XMPP
address), and read from one, so that output leaves a session by a path I
allowed and not by copy and paste.*

### When this is the right tool, and when it is not

- **Right:** the remote host has **no credentials** for the endpoint, and
  should not get any. A build box, a customer's machine, a container. The
  only identity in play is on the operator's machine.
- **Not needed:** an agent session on a fleet host that already holds its own
  setlist and chat tools. It writes there itself, as itself. That path is
  better: the endpoint sees who really wrote. This feature does not replace
  it.

## Interface

### The address of an endpoint

An endpoint is named by a short URI: a scheme, a colon, and the rest.

| Address | Means | Who defines the part after the colon |
|---|---|---|
| `pasteboard:` | the local pasteboard (FDR 0024; `pasteboard` alone still works) | posh |
| `setlist:OWNER/NAME#N` | one item on the operator's work board | setlist |
| `clown:REPO/SESSION/NAME` | one agent session, by its fully-qualified id | clown |
| `xmpp:USER@HOST` | one chat address (the `xmpp:` URI form of RFC 5122) | troupe |

- posh reads only the scheme. The rest is the business of the program that
  serves that scheme. posh checks only that it is UTF-8, has no control
  characters, and is at most 255 bytes.
- A scheme the local machine does not serve is refused. There is no fallback.

### On the remote host

    posh sink write <endpoint> [--label TEXT]     # stdin  -> the endpoint
    posh sink read  <endpoint> [--label TEXT]     # the endpoint -> stdout

These are the generic verbs the operator ruled for in FDR 0024 (Q5). `posh
copy` is `posh sink write pasteboard:`. Exit statuses and refusal lines are
FDR 0024's, with the endpoint named in the line.

### On the local machine: one helper per scheme

posh does not speak to setlist, to clown or to an XMPP server. For each
scheme, the operator's machine names **a helper program**, and the repository
that owns the endpoint ships it. posh runs the helper; the helper holds the
credentials.

    # proposed: <config>/posh/sinks.toml on the LOCAL machine
    [sink.setlist]
    command = ["setlist", "sink"]
    ops     = ["write", "read"]

    [sink.xmpp]
    command = ["troupe", "sink"]
    ops     = ["write"]

A scheme that is not in this file does not exist for posh. The file is empty
by default, so a fresh install serves the pasteboard only.

The helper contract is small, and the same for every scheme:

| posh runs | stdin | The helper answers |
|---|---|---|
| `HELPER describe ADDRESS --op write\|read` | nothing | A short TOML document on stdout: the address in its full form, a one-line title, the name it will act under, and what a write will do in one line. Exit non-zero: the address does not exist or cannot be used. |
| `HELPER write ADDRESS --from-host HOST [--label TEXT]` | the content | Exit 0 when the endpoint accepted it, and one line on stdout naming what was made (a link, an id). Non-zero and one line on stderr otherwise. |
| `HELPER read ADDRESS --from-host HOST` | nothing | The content on stdout, exit 0. |

- `describe` is how the prompt can show something **the local machine
  vouches for** (the item's real title), next to what the remote host claims.
- posh gives the helper the host name it knows. It does **not** pass the
  remote's claimed session or program as facts.
- A helper has 10 seconds. After that it is killed and the request fails.
- A helper is an ordinary local program of the operator. posh starts it
  without a shell, with the arguments above and nothing from the remote host
  in the command line except the address and the label, each as one argument.

### The prompt

The banner, as in FDR 0024, never takes the keyboard:

    box:dev asks to WRITE to setlist:linenisgreat/posh#269 (212 bytes) - Ctrl-^ to answer (27 s)

`Ctrl-^` opens the prompt. A **write** to a setlist item:

    ╔═ Sink: WRITE to a setlist item ══════════════════════════╗
    ║ box wants to send text to a place OUTSIDE this machine.  ║
    ║ Once sent, it cannot be taken back.                      ║
    ║                                                          ║
    ║ host       box           (posh 0.4.3+abc1234)            ║
    ║ this machine says (setlist):                             ║
    ║   to       linenisgreat/posh#269                         ║
    ║            "Design: a posh tool that reads and writ…"    ║
    ║   does     posts ONE comment, as  relay-for-operator     ║
    ║ box says   session dev, program "claude", label          ║
    ║            "status"                                      ║
    ║ size       212 bytes, 4 lines                            ║
    ║ text       Part 1 has landed.␤                           ║
    ║            Head f4b24bfd on master.␤                     ║
    ║            …2 more lines                                 ║
    ║                                                          ║
    ║ / _                                                      ║
    ║ > Deny                                                   ║
    ║   Allow once                                             ║
    ║   Allow writes from box to THIS item until I detach      ║
    ║   Deny, and stop asking until I detach                   ║
    ║   Show the whole text                                    ║
    ╚══════════════════════════════ 24 s left · Esc: not now ══╝

A **read** of the same item:

    ╔═ Sink: READ a setlist item ══════════════════════════════╗
    ║ box wants to READ from a place only this machine can     ║
    ║ reach. After you allow it, box has the text.             ║
    ║                                                          ║
    ║ host       box           (posh 0.4.3+abc1234)            ║
    ║ this machine says (setlist):                             ║
    ║   from     linenisgreat/posh#269                         ║
    ║            "Design: a posh tool that reads and writ…"    ║
    ║   gives    the item's title, state and text (3.1 KiB)    ║
    ║ box says   session dev, program "claude"                 ║
    ║                                                          ║
    ║ / _                                                      ║
    ║ > Deny                                                   ║
    ║   Allow once                                             ║
    ║   Deny, and stop asking until I detach                   ║
    ║   Show what would be sent                                ║
    ╚══════════════════════════════ 24 s left · Esc: not now ══╝

What is new against FDR 0024's prompt:

- **Three sources, three places.** What posh knows (the host). What this
  machine's helper says (the endpoint's real name and title, and what will be
  done under which name). What the remote host claims. They are never mixed.
- **The address is shown as the helper resolved it**, not as the remote typed
  it. A look-alike address shows its real target.
- **The warning is stronger:** a pasteboard write can be undone by copying
  something else. A comment or a message cannot.
- **If `describe` fails, the prompt still opens** and says so: "this machine
  could not find that item". The only choices are the two Deny rows. The
  remote host is told the same as for any Deny (see threat 4).
- `describe` runs when the operator opens the prompt, not when the banner
  appears. A flood of requests therefore causes no calls to the endpoint.

### What a grant covers

| Choice | Covers | Ends |
|---|---|---|
| Allow once | this one request, this exact text | at once |
| Allow writes from box to THIS item until I detach | later **writes** from the same host to the **same resolved address**, each at most 64 KiB | when this viewport detaches or exits |
| Deny | this one request | at once |
| Deny, and stop asking until I detach | every later request of the same kind from the same host **to this scheme** | when this viewport detaches or exits |

- A standing grant names **one address**. There is no grant for a whole
  scheme, and none for "everything from this host".
- **No standing grant for reads**, as in FDR 0024.
- A grant for the pasteboard does not cover any named endpoint, and the other
  way round.
- Every write under a standing grant is announced in the banner, with what
  the helper said it made: `box posted a comment on linenisgreat/posh#269`.
- Grants live in the viewport process and are never written to disk.

### Timeouts, refusals, limits

All of FDR 0024's rules hold unchanged: 30 seconds, no viewport means
refused, four waiting requests per connection, the pause after a Deny, 1 MiB.
Two additions:

| Reason on stderr | Exit | When |
|---|---|---|
| `this machine does not serve "xmpp:" endpoints` | 3 | the scheme is not in the local file, or the client is older |
| `the endpoint refused: <the helper's line>` | 3 | after an Allow, the helper exited non-zero |

### Levers

| Lever | Where | Proposed default | Effect |
|---|---|---|---|
| the `[sink.*]` tables | local machine | none | A scheme exists only when listed. Removing a table is the off switch for it. |
| `ops` in a table | local machine | `["write"]` | Reads of a scheme are refused unless `read` is listed. |
| `POSH_PASTEBOARD` | both | as FDR 0024 | Unchanged, and only for the pasteboard. |
| `POSH_SINKS=off` | local machine | unset | Named endpoints are refused whatever the file says; the pasteboard is not touched. |
| `POSH_SINKS=off` | remote host | unset | `posh sink` refuses a named endpoint there without asking. |

## Three worked examples

### A setlist item

A build box has finished a long run. Its script reports on the work item:

    $ summarise-run | posh sink write 'setlist:linenisgreat/posh#269' --label "build result"

1. The banner appears in the operator's client. He presses `Ctrl-^`.
2. posh runs `setlist sink describe setlist:linenisgreat/posh#269 --op write`.
   The prompt shows the item's title and "posts ONE comment".
3. He chooses *Allow once*. posh runs `setlist sink write …` with the text on
   stdin. The helper posts the comment with the forge credential that is
   already on his machine, marked as relayed from host `box`.
4. The script gets exit 0. The banner says `box posted a comment on
   linenisgreat/posh#269`.

A read, for a box that needs the item's text:

    $ posh sink read 'setlist:linenisgreat/posh#269' > item.txt

What setlist decides, not posh: what a write may do (this record asks for a
plain comment only, see threat 2), what a read returns, and how the comment
is marked.

### A clown session

A long job on a machine with no chat credentials wants to tell an agent
session that its input is ready:

    $ echo "the dataset is at /srv/out/run-41" | posh sink write 'clown:circus/keen-aspen/clarabell'

1. posh runs the helper for `clown:` with `describe`. The prompt shows the
   session's full id, whether it is live, and its description.
2. On *Allow once* the helper delivers one message to that session.
3. The session receives it **as relayed content from host `box`**, not as a
   message from the operator and not as a message from a coordinator.

What clown and troupe decide: how a fully-qualified id is resolved, how the
message is carried, and how the receiving agent is shown that this is data
from a relay (threat 3). A read of a clown session is not proposed (Q3).

### An XMPP address

A deploy script pages a person:

    $ echo "deploy of api finished: 3 warnings" | posh sink write 'xmpp:alex@chat.example.org'

1. `describe` shows the address and the name the message will be sent under.
2. On *Allow once* the helper sends one chat message.
3. The script gets exit 0 when the helper says the server took the message.
   That is not proof that a person read it, and the exit line says so.

What troupe decides: the sending identity, how the body is marked, and
whether delivery can be confirmed. A read of an XMPP address is not proposed
(Q3).

## How it is carried

```plantuml
@startuml
title A write to a named endpoint
actor Operator
box "remote host" #EEF
participant "program" as P
participant "posh sink" as T
participant "posh-server mux" as S
end box
box "local machine" #EFE
participant "mux endpoint" as E
participant "viewport\n(posh client)" as V
participant "helper\n(setlist sink)" as H
end box
participant "the endpoint\n(setlist)" as X

P -> T : text on stdin,\naddress as argument
T -> S : local socket
S -> E : sink channel (RFC 0018)\nOPEN: WRITE, endpoint = address,\nthen the text
E -> V : SinkAsk
V -> Operator : banner
Operator -> V : Ctrl-^
V -> H : describe ADDRESS
H -> X : look up (operator's credential)
H --> V : title, acting name
V -> Operator : prompt
Operator -> V : Allow once
V -> H : write ADDRESS, text on stdin
H -> X : post (operator's credential)
H --> V : exit 0, "comment 24100"
V -> E : SinkAnswer ok
E -> S : done
S -> T : done
T --> P : exit 0
@enduml
```

```plantuml
@startuml
title Where each secret and each decision lives
node "remote host" {
  [program]
  [posh sink]
  note bottom of [posh sink] : has the address and the text\nhas NO credential
}
node "local machine" {
  [viewport] as V
  [helper] as H
  database "credentials\n(forge token, chat login)" as C
  note bottom of V : holds the grants\nasks the operator
  H --> C : reads
}
cloud "endpoint" as X
[posh sink] ..> V : roaming connection\n(address, text, answer)
V --> H : runs, after the operator said yes
H --> X : speaks the endpoint's protocol
@enduml
```

On the wire nothing new is needed beyond RFC 0018:

- The `endpoint` field of the open body carries the address. Its 255-byte
  limit is the address limit above.
- The `SINK` capability entry gains a list of the schemes the client serves,
  each with its `op` bits (RFC 0018 §7 and §10). A server refuses its caller
  itself for a scheme that is not listed.
- **An older peer:** a client that knows only the pasteboard sends no scheme
  list, and answers an unknown endpoint with `unsupported`. A server that
  knows only the pasteboard never sends another name. Neither needs a new
  capability id or a version bump: the scheme list is the appended field
  RFC 0018 §7 already reserves.

## Which part is whose

| Part | Owner |
|---|---|
| The verbs, the channel, the banner and prompt, grants, limits, the helper contract, the local file | **posh** (this record, RFC 0018) |
| `setlist sink`: describe, write (a plain comment), read (the item's text); the mark on a relayed comment; that a relayed comment is never a ruling | **setlist** |
| Resolving `clown:REPO/SESSION/NAME`; showing relayed content to an agent as data, not as an instruction | **clown** |
| `troupe sink` for `xmpp:` and for carrying a `clown:` message; the sending identity; the mark on the body | **troupe** |
| An MCP tool that wraps `posh sink` | **moxy** (as FDR 0024 says; not filed yet) |

The owning repositories have one issue each that names this record:
setlist#21, troupe#121 and clown#394 (all filed 2026-12-26, none groomed).
Their internals are theirs to design.

## Threat model

FDR 0024's thirteen threats all still apply. These are the ones that named
endpoints add or change.

| # | Threat | What the design does |
|---|---|---|
| 1 | **A remote host speaks with the operator's voice.** The helper uses the operator's credential, so the endpoint may see the operator as the author. | The prompt shows the name the write goes out under. This record asks each owner for a **distinct, marked identity or mark** for relayed content (Q2), and gives the helper the host name for it. **Not solved by posh alone:** it depends on each helper. |
| 2 | **A relayed write is taken for an operator ruling.** On setlist, a comment in the right form is a decision. | posh cannot check a comment's meaning. The setlist issue asks that the helper posts plain comments only, and that setlist's reader never takes relayed content as a ruling, an answer or a touch. Until setlist confirms this, the `setlist:` scheme should not be switched on. |
| 3 | **Prompt injection into an agent.** A message to a clown session is text an agent will read and may act on. | The clown issue asks that relayed content reaches the agent marked as data from a relay on a named host. **Not solved** for an agent that obeys data. The operator sees the whole text before it is sent, unless he gave a standing grant. |
| 4 | **Probing.** A hostile host asks for many addresses to learn which items, sessions or people exist. | Nothing the helper learns reaches the remote host before the operator allows the request. A `describe` that fails looks, to the remote, like a Deny. `describe` runs only when the operator opens the prompt. |
| 5 | **A look-alike address** (`posh#269` in another owner's repository, a JID that differs by one letter). | The prompt shows the address as the helper resolved it, with the title the endpoint gives. A standing grant is bound to the resolved address. **Not solved:** an operator who does not read the line. |
| 6 | **A standing grant is used to spam or to leak.** | A grant is one address, writes only, 64 KiB each, announced each time, and dies with the viewport. |
| 7 | **A read hands over private content** (an item in a private repository, a chat history). | Reads are off per scheme until listed. Every read is prompted, with no standing grant. The prompt says what kind of content and how much. This record proposes no read at all for `clown:` and `xmpp:` (Q3). |
| 8 | **A hostile address attacks the helper** (an option that looks like `--flag`, shell characters). | No shell. The address and the label are each one argument, after a `--`. Control characters are refused by posh. The helper must still treat the address as hostile input; each owner's issue says so. |
| 9 | **A helper is replaced** by a program of the attacker on the local machine. | Out of scope, as in FDR 0024: an attacker who can change the operator's local files already has the credentials. The file is read from the operator's own config directory only, never from the remote host or the working directory. |
| 10 | **The credential leaks to the remote host.** | It never crosses the connection. posh never holds it. The remote gets a yes or a no, and for a read the content. The line the helper prints on success is shown locally and is **not** sent to the remote host. |
| 11 | **An endpoint is slow or down.** | The helper has 10 seconds. The remote gets `the endpoint refused`. Nothing is queued or retried by posh. |

## Approaches compared

| | A. posh speaks each protocol itself | B. A local helper per scheme (**recommended**) | C. The remote host holds its own credentials | D. Forward a local service's socket to the remote host |
|---|---|---|---|---|
| Credentials | in posh | with the endpoint's own tool, local only | on every remote host | local, but any remote program can use the socket |
| Operator's say | prompt | prompt | none (it is not posh's path) | none per request |
| New endpoint costs | a posh release, and the protocol's code in posh | a table in a file; the owner ships the helper | a login on each host | a service to write and forward |
| Fits "do not design their internals" | no | yes | yes | no |
| Who wrote, as the endpoint sees it | the operator | the helper decides, and can mark it | the remote host itself (the truth) | the operator |

- **A** puts an XMPP client and a forge client inside a terminal tool, and
  ties each endpoint's changes to posh's releases. Rejected.
- **C** is the right answer where it is possible, and stays so (see "When
  this is the right tool"). It cannot serve a host that must not hold a
  credential.
- **D** is the forwarded agent's shape. It gives every program on the remote
  host the endpoint without a question, unless the service itself asks; that
  is this design with the prompt moved into every service.
- **B** keeps posh generic (one contract, any scheme), keeps credentials with
  the tool that already has them, and lets each owner decide what a write
  means. It is the shape of `git`'s remote helpers and of cutting-garden's
  scheme plugins.

## Open questions for the operator

Each is the operator's to decide. They are posted through setlist on
posh#269. The record is written as if each recommendation holds; the
ruling's commit corrects it where it does not.

**Q1. Where does the local machine name its helpers?**
- Option 1: one environment variable per scheme (`POSH_SINK_SETLIST_CMD`).
- Option 2: one TOML file in posh's config directory, with a table per scheme.
- Recommendation: Option 2. A scheme has a command and a list of served
  operations, which is a small structure, not one string. It would be posh's
  first config file; posh's man pages name none today.

**Q2. Under whose name does a relayed write go out?**
- Option 1: the operator's own identity, unmarked.
- Option 2: the operator's own identity, with a mark the helper adds that names the host it came from.
- Option 3: a separate relay identity per endpoint, which is not the operator's own, plus the mark.
- Recommendation: Option 3 where the endpoint can give one, Option 2 as the
  step before it. The operator's own name on text a remote host wrote lets a
  host speak as the operator; Option 1 should not ship.

**Q3. Which reads exist?**
- Option 1: reads for all three schemes.
- Option 2: a read for a setlist item only; none for a clown session or an XMPP address.
- Option 3: no reads of named endpoints at all in the first version.
- Recommendation: Option 2. An item's text is one clear thing. "Read a
  session" or "read an address" means reading someone's messages, which
  nobody has asked for and which cannot be taken back.

**Q4. How wide may a standing write grant be?**
- Option 1: none; every write to a named endpoint is asked.
- Option 2: one resolved address, from one host, until the viewport detaches.
- Option 3: a whole scheme, from one host, until the viewport detaches.
- Recommendation: Option 2. A script that reports ten times on one item is
  the real case. A whole scheme lets a host write to every item and person.

**Q5. Which scheme is built first?**
- Option 1: `setlist:`.
- Option 2: `xmpp:`.
- Option 3: `clown:`.
- Recommendation: Option 2. A chat message to a person has the smallest
  blast radius: it cannot become a ruling and no agent acts on it. `setlist:`
  waits for setlist's answer on threat 2, `clown:` for clown's on threat 3.

## Limitations

- **Text only**, as FDR 0024.
- **One request, one message.** No stream, no subscription, no waiting for a
  reply from the endpoint.
- **No delivery proof.** Exit 0 means the helper said the endpoint took it.
- **The remote learns nothing about what was made.** A script cannot get the
  comment's link back. (It could be added as a later field; it is a small
  leak, so it is left out first.)
- **A viewport must be attached**, as FDR 0024.
- **Only as safe as each helper.** posh cannot check that a helper marks its
  writes or refuses dangerous ones.
- The helper commands in this record (`setlist sink`, `troupe sink`) are
  **proposed names**. Neither exists; their owners may choose others.

## What it would measure

FDR 0024's counters, split by scheme: prompts shown, granted, refused, timed
out; bytes written and read; and, new here, helper failures and helper
run time.

## Rollback

Remove a `[sink.*]` table to drop one scheme. `POSH_SINKS=off` on the local
machine drops all named endpoints and leaves the pasteboard alone. Neither
needs a deploy.

## More Information

- FDR 0024: the pasteboard tool, the prompt and the grants this builds on.
- RFC 0018: the wire contract; §10 holds the named-endpoint additions.
- posh#272: the issue to build FDR 0024. This record's build comes after it.
- `ajour(7)`, `piggy-acts(7)`: a standing grant as a signed act is not
  proposed here either; a viewport-lifetime grant held in memory is the
  narrow first step.
- RFC 5122: the `xmpp:` URI form.
- posh#269: the request.
