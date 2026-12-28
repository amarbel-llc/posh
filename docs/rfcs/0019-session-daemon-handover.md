---
status: proposed
date: 2026-12-28
---

# Session Daemon Hand-over (`HANDOVER`)

## Abstract

This document specifies how a running session daemon hands its live session
(the shell's PTY master, the listening socket, every attached client, and the
screen state) to a process of a newer build without ending the user's shell.
It names one of two prototyped ways, **A** (the old process execs the new
build and stays the shell's parent), gives the control-socket protocol both
ways share, the refusal and failure outcomes before, during and after the
hand-over, and the measurements behind the choice. It is the prototype step
of FDR 0017 Phase 2 (posh#164, posh#276). Nothing in this document is
reachable from a user command, key or setting: the control socket is bound
only by a test.

## Introduction

FDR 0017 says a session daemon cannot be upgraded without ending the shell:
the daemon is the shell's parent (only it can `waitpid` for the exit status),
owns the PTY master, and kills the process group when it ends. posh#276 asks
for a prototype of both parentage answers the FDR left open, measured side by
side. The two answers:

- **A, exec in place.** The old process writes the hand-over state to a
  `memfd`, clears close-on-exec on the descriptors it keeps, and `exec`s the
  new build. The pid does not change, so the shell's parent is unchanged and
  no old code remains. After the `exec` there is no way back.
- **B, caretaker.** The old process sends the state and the descriptors
  (`SCM_RIGHTS`) to a new process, waits for `TAKEN`, closes everything but
  the PTY master, and stays only to `waitpid` the shell and report the exit
  status over the control connection. The new process runs the session.

Both rest on the same first steps: an onlooker step that proves the new build
can reproduce the screen before anything is irreversible.

## Requirements Language

The key words "MUST", "MUST NOT", "REQUIRED", "SHALL", "SHALL NOT", "SHOULD",
"SHOULD NOT", "RECOMMENDED", "MAY", and "OPTIONAL" in this document are to be
interpreted as described in RFC 2119.

## Specification

### 1. The control socket

The old daemon MAY bind `<session>.handover` next to the session socket. A
daemon built for production MUST NOT bind it (in the prototype only a
test passes the `Sender`; there is no flag, variable, key or command). The
daemon serves it before it reads the PTY, so output not yet read stays in the
kernel buffer and goes with the master.

Messages are `[kind u8][len u32 LE][payload]`, with descriptors in
`SCM_RIGHTS` ancillary data. Every step has a 5 s timeout; a timeout is a
failure of that step.

| kind | name | direction | payload |
|---|---|---|---|
| 1 | `HELLO` | new → old | protocol number (1) |
| 2 | `HELLO_ACK` | old → new | old build string |
| 3 | `REFUSE` | old → new | reason text |
| 4 | `SNAPSHOT_REQ` | new → old | empty |
| 5 | `SNAPSHOT` | old → new | rows, cols, `dump_vt()` bytes, `dump_text()` |
| 7 | `ABORT` | either | empty; the old daemon goes on serving |
| 8 | `COMMIT_FDS` | new → old | (B) request the state and descriptors |
| 9 | `STATE` | old → new | manifest; with B, the descriptors |
| 10 | `TAKEN` | new → old | (B) the new process serves; the old becomes the caretaker |
| 11 | `COMMIT_EXEC` | new → old | (A) the executable, arguments and environment to exec |
| 12 | `EXECING` | old → new | (A) the old process is about to exec |
| 13 | `EXITED` | caretaker → new | (B) the shell's exit status |

Kind 6 is unused.

### 2. The onlooker step

The new build connects, sends `HELLO`, requests a snapshot, replays the
`dump_vt()` bytes into a new `Terminal` of the same size, and compares that
terminal's `dump_vt()` and `dump_text()` with the snapshot's. Anything but
equality is a failure and the new build sends `ABORT`; the old daemon is
unchanged. The step reads state only and sends no `Tag::Init`, so it takes no
part in size arbitration, input or the kitty-keyboard query policy.

The old daemon MUST refuse (`REFUSE`) a commit while an overlay, a modal or a
recording is active, or while the parser is mid-escape or the
screen-switch filter holds bytes, because `dump_vt()` does not carry those.
The refusal is the safe outcome; the new build retries or gives up.

### 3. The state

`STATE` carries: the session name, group and socket directory, the geometry,
the `dump_vt()` bytes and `dump_text()`, the shell pid, session kind, info
command, working directory, whether a status listener exists, the descriptor
numbers (A only), and for each client: rows, cols, the capability table,
whether its `Tag::Init` was applied, the last input time, the unread input
bytes, the unwritten output bytes, and the newest frame number sent.

The new daemon rebuilds each client with the code an attach already runs: a
synthetic `Tag::Init` (`encode_resize` plus the capability table), then
`maybe_enable_frames`, the history cursor and scrollback floor (rebuilt, not
carried), the unread input and the unwritten output. It then queues a fresh
keyframe (or flat dump) for each client. A frame client therefore sees the
same resync it sees on any reattach.

**Frame numbering.** A fresh `FrameProducer` numbers from zero, and a client
drops a frame numbered below what it has applied as stale (the posh#162
wedge). The new producer MUST continue above the number carried in `STATE`
(`FrameProducer::resume_at`), and its first frame is a `Full`. Two tests (A
and B) attach a relay-style `CAP_LOSSY` client and assert the numbering never
goes back and a keyframe follows.

### 4. A: exec in place

1. The new build sends `COMMIT_EXEC` (the exe path, arguments, environment).
2. The old daemon writes `STATE` to a `memfd`, clears close-on-exec on the
   PTY master, the listeners, every client stream and the `memfd`, sends
   `EXECING`, and `exec`s with `POSH_HANDOVER_STATE_FD` set.
3. If `exec` fails the old daemon restores close-on-exec and serves on; the
   new build sees the control connection close.
4. The exec'd image reads the state from the descriptor and resumes through
   the same `Daemon` loop and teardown; it reaps the shell as its parent.

### 5. B: caretaker

1. The new build sends `COMMIT_FDS`. The old daemon replies `STATE` with the
   descriptors `[master, listener, status listener?, client streams...]`.
2. The new build sends `TAKEN` once it holds them and serves.
3. The old process closes everything but the master and the control
   connection, `waitpid`s the shell, and sends `EXITED` with the status.
   The new daemon holds `Reaper::Caretaker` and reports that status to its
   clients when the shell ends.

### 6. Failure outcomes (tests)

| when | A | B |
|---|---|---|
| the new build ends or fails before the commit | old serves, unchanged | old serves, unchanged |
| the new build ends after `COMMIT_*` and before `TAKEN`/exec | old serves | old serves |
| `exec` itself fails | old serves | — |
| the new image fails after the exec | the PTY master closes with the process; the shell gets a hang-up and the session ends | — |
| the new process ends after `TAKEN` | — | the shell stays alive under the caretaker, but nothing serves the session |

Neither way has a way back after its point of no return (the exec for A,
`TAKEN` for B). The tests that pin these rows are
`the_onlooker_step_sees_an_equal_screen_and_changes_nothing`,
`b_a_successor_that_dies_before_taken_leaves_the_old_daemon_serving`,
`a_a_failed_exec_leaves_the_old_daemon_serving`,
`a_a_new_image_that_fails_after_the_exec_takes_the_shell_with_it` and
`b_a_successor_that_dies_after_taken_leaves_the_shell_but_not_the_session`.

## Measurements

Host: the development laptop (8 logical CPUs, an unoptimized `cargo test`
build, one run per row), a 1-minute load average of 9.5 at the time, a
`debug` build. These are single runs, not a statistical result.

A shell prints 9000 numbered lines; the viewer starts the hand-over when it
sees line 500 (paced: a 20 ms sleep every 100 lines) or at the start (flood:
no sleeps, 70 bytes of padding a line). "Longest gap" is the longest time
between two output chunks at the viewer, measured from the hand-over on,
polled at 5 ms.

| run | longest gap | lines lost | lines doubled | exit status reported |
|---|---|---|---|---|
| paced, no hand-over | 31 ms | 0 | 0 | yes |
| paced, A | 30 ms | 0 | 0 | yes |
| paced, B | 32 ms | 0 | 0 | yes |
| flood, no hand-over | 11 ms | 0 | 0 | yes |
| flood, A | 59 ms | 0 | 0 | yes |
| flood, B | 59 ms | 0 | 0 | yes |

The load test is `under_load_a_handover_loses_and_doubles_nothing`; it is
`#[ignore]`d so a loaded builder cannot fail the merge gate, and runs with
`cargo test -p posh --bin posh under_load -- --ignored --nocapture`. The
trial (`just debug-handover-trial`) runs the same load against two builds. A
trial on 2026-12-28 on the same host (load about 12): 8 hand-overs, 0 lines
lost, 0 doubled, exit status reported every time, longest gap 16 to 40 ms; both
builds were copies of one binary.

Under the flood a hand-over adds about 50 ms to the longest gap, the same
for A and B, within what one run can tell. Lines are counted from the daemon's
own history after the run. Not measured: the resident size of the caretaker,
the pause under an optimized build, or any session with a large scrollback.

## Decision

**Way A**, exec in place. This is a judgement from the table above and the
following, and the operator decides:

- The measurements do not separate A and B.
- A keeps the daemon pid, so `posh list`, the status record and any service
  manager that tracks the daemon's pid see no change; B changes the pid.
- A leaves no old code resident. B leaves one caretaker per session running
  the old binary, which pins its store path until the shell ends.
- Both have the same point of no return, and for both the new build can
  prove, before it, that it reproduces the screen (section 2).
- A's cost is that the new image must start from a descriptor and an
  environment variable; the prototype shows that is a small amount of code.

## What the old build needs (the sender side)

The old build must already contain the control socket, the `STATE` encoder
and the exec path, so the first upgrade under this scheme is still a drain
(FDR 0017: the flag day). The smallest part that ships first and lies unused:
the `Daemon` / `run_daemon` split of `daemon_main`, the `State` encoder, and
the control socket's server, none of which is bound without a switch. The
follow-up steps are filed as issues linked from posh#164.

## Security Considerations

The control socket is a local unix socket in the session's own directory,
beside the session socket. The prototype sets no mode on it and checks no
peer: it relies on the directory's mode alone. A connection to it can take the
PTY master, so before the socket is ever bound outside a test it MUST be mode
0600 and MUST check that the peer is the same uid (`SO_PEERCRED`).
