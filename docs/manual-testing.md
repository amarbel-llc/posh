# Manual test plan: posh (Rust rewrite)

Hands-on smoke pass for the merged rewrite (Waves A–C of the
[#34](https://code.linenisgreat.com/posh/issues/34) campaign). Follow
top-to-bottom on a fresh clone; each section ends with what you should see.

## 0. Build

posh is the flake's default package
([#33](https://code.linenisgreat.com/posh/issues/33)):

```sh
nix build                 # or: just build-rust
P=$PWD/result/bin/posh    # bin/posh-server is installed alongside
```

For an iterative dev-loop build instead:
`just debug-cargo build --release --workspace` → `target/release/posh`.

Both ends of any remote test need a UTF-8 locale (`LC_ALL=C.UTF-8` works).

## 1. Session persistence (zmx side)

```sh
$P demo                  # bare name = attach; creates session + your shell
# type a few commands, then detach: Ctrl-\
$P list                  # demo listed, clients=0
$P attach demo           # reattach
$P kill demo
```

- [ ] Detach returns you to your shell cleanly (no raw-mode garbage).
- [ ] Takeover/restore (FDR 0002): attach from a prompt with visible
      history; after detach the *pre-attach* screen is back — old prompt,
      old output, cursor on the shell line. Same after session exit.
- [ ] Reattach replays the screen: prior output, cursor position, modes.
- [ ] Inside the session: open `vim`, quit it → session shell screen
      repaints in place; then detach → original outer screen restored
      (the inner alt-screen cycle must not leak to the outer terminal).
- [ ] Inside the session: run `reset` (RIS) → session screen resets but
      the outer terminal stays on posh's screen; detach still restores.
- [ ] `posh --no-init attach demo` → no alt-screen switch (attach clears
      in place like pre-FDR-0002); detach leaves the session's last
      screen visible, prompt usable.
- [ ] `posh list` counts clients correctly before/after.
- [ ] Exit status: `$P attach ec sh -c 'exit 7'; echo $?` prints 7 (#18).

## 2. Signal handling (#14 — newest fix, highest attention)

```sh
$P demo                          # terminal A
pgrep -f 'posh attach demo'      # terminal B
kill <client-pid>                # SIGTERM
```

- [ ] Terminal A: client exits **code 0** (`echo $?`), prompt returns with
      echo/line-editing intact, no mouse/paste modes latched.
- [ ] Session survives: `$P list` still shows it; reattach replays.
- [ ] While attached: `Ctrl-Z` then `fg` → screen repaints.
- [ ] Repeat the kill with `SIGINT` and `SIGHUP` — same clean exit.

## 3. Remote loop on localhost

```sh
$P server -- fish                # prints: POSH CONNECT <port> <key>
POSH_KEY=<key> $P client 127.0.0.1 <port>
```

- [ ] Interactive shell works; quit sequence `Ctrl-^` then `.` exits clean.
- [ ] Quit restores the pre-connect shell screen (FDR 0002); the
      `posh: [client exited]` notice prints on it. `Ctrl-^ Ctrl-Z` suspend
      shows the shell screen, `fg` returns to the session repainted.
- [ ] SIGTERM the client from another terminal → clean exit **and** the
      server winds down (`pgrep -f 'posh server'` goes empty) instead of
      lingering until the 60s peer timeout.
- [ ] `POSH_PREDICTION=always` before the client → speculative local echo
      visible (predictions underlined on a slow link).
- [ ] Optional probe (#25): in the remote shell run
      `printf '\033[?40h\033[?3h'` (132-column mode) — the client must NOT
      garble; the local render stays at your tty width.

## 4. Cross-host

```sh
$P user@otherhost                # mosh-style: plain roaming shell
$P ssh otherhost                 # explicit form (for bare ssh aliases)
$P otherhost:dev                 # persistent session over the transport
$P list otherhost:               # remote session listing
$P -g work otherhost:w1 --detach -- sleep 600   # detached spawn (#67)
$P -g work list otherhost:       # group-scoped remote listing (#66)
```

All run `posh-server new` over ssh (the session form wraps an inner
`posh attach`). Server-host requirements: `posh-server` AND `posh` on the
**non-interactive ssh PATH** (the nix package installs both; for a cargo
build, symlink `target/release/posh` to `~/.local/bin/posh-server`) —
otherwise the wrapper reports "did not find posh server startup message"
— and UDP 60001–60999 reachable.

- [ ] Session comes up; typing survives suspending the laptop / switching
      networks (roaming).
- [ ] "Last contact N seconds ago" banner appears ~6.5s after cutting the
      network, clears on reconnect.
- [ ] `posh otherhost:dev`, `Ctrl-\` to detach, reattach from a second
      machine: full replay, both machines can take turns.
- [ ] Exit the session shell with `exit 3`; `echo $?` locally prints 3.
- [ ] `posh otherhost:<Tab>` completes the remote session names (second
      Tab is instant — cached).
- [ ] Detached spawn (#67): `posh -g work otherhost:w1 --detach -- sleep 600`
      returns promptly (no attach, no roaming client), printing the remote
      `session "w1" created`/`already exists` status. Re-running it is
      idempotent. A later `posh -g work otherhost:w1` attaches to that same
      running session. (`-g work` and the target form `otherhost:work/w1`
      are equivalent — the group resolves from the target, else `-g`.)
- [ ] Group-scoped remote listing (#66): `posh -g work list otherhost:`
      lists `w1` as `otherhost:work/w1` (pastes back into the same group);
      `posh list otherhost:` (default group) does NOT show it.

## 5. SSH agent forwarding (FDR 0004)

Forwarding is on by default whenever a local agent exists. Prereq: a local
agent holding a key — `ssh-add -l` on the machine you're sitting at shows a
fingerprint. That fingerprint is the proof target.

```sh
ssh-add -l                       # note the SHA256 fingerprint(s)
$P otherhost:dev                 # forwarding is on by default; -A to force + warn loudly
# ...then, inside the forwarded session:
echo $SSH_AUTH_SOCK              # => <base>/agent/sock (e.g. $XDG_RUNTIME_DIR/posh/agent/sock)
ssh-add -l                       # must list the SAME fingerprint as locally
ssh -T git@github.com            # or: git ls-remote <a key-only repo> — a real auth over the forwarded key
```

- [ ] Inside the session, `ssh-add -l` lists the **same** fingerprint your local
      agent holds — the remote `ssh-add` is talking to your local agent through
      posh. (`-A`/`--forward-agent` forces it on and warns if no agent is found;
      `-a`/`--no-forward-agent` or `POSH_FORWARD_AGENT=no` disables it.)
- [ ] A real operation authenticates: `ssh -T git@github.com` greets you by name,
      or a `git ls-remote`/`git push` against a key-only repo succeeds.
- [ ] Diagnostic: `Ctrl-^` → **Show agent-forwarding debug info**. Two lines
      composite over the session —
      `agent-fwd: on sock=<local agent> peer-advertised=yes channels=N …` and
      `server: endpoint=up channels=N next_chan=M symlink=ok`. Run `ssh-add -l`
      again while watching: `channels` ticks up for the in-flight request.
- [ ] Roam: switch networks (toggle wifi/VPN) mid-session, then `ssh-add -l`
      again — still lists the key (the agent socket is stable across the roam).
- [ ] Forwarded once: open a SECOND `$P otherhost:dev`; both sessions' `ssh-add
      -l` work, and `agent/sock` points at the newest connection (its diagnostic
      shows `symlink=ok`; the older connection keeps serving).

Reading the diagnostic when it is NOT working:

- `peer-advertised=no` — the server is not forwarding at all (most common
  misconfig: server-side `POSH_FORWARD_AGENT=no`, or no local agent was found so
  the client never advertised).
- `server: endpoint=down` — server-side forwarding is off (or an older server).
- `server: … symlink=broken` — another posh server stole the well-known symlink.

## 6. Single-model relay (RFC 0008 Phase 3)

The remote `host:session` bootstrap is the frame RELAY by default: `posh-server`
connects to the session daemon's socket and forwards its `ServerFrame` stream over
UDP, instead of running an inner `posh attach` in a second PTY. One terminal
model, server-side. `POSH_RELAY=0` forces the legacy inner-attach bootstrap; a
daemon that does not emit frames (an older / pre-frames daemon — a current
daemon always frames; the `POSH_SESSION_FRAMES=0` opt-out is retired, posh#171)
makes the relay auto-fall-back to the legacy
inner-attach path at runtime, so both a frames-on and a frames-off remote daemon
work with no flag day.

```sh
$P otherhost:dev                 # default: single-model relay bootstrap
# on otherhost, in another shell, while attached:
just debug-posh-procs            # or: pgrep -af posh-server; pgrep -af 'posh attach'
```

- [ ] Single model: on the server host the process table shows a `posh-server`
      running the `relay` verb (`posh-server new … relay -g <grp> dev`) and NO
      inner `posh attach` child under it. (The legacy path, by contrast, shows a
      `posh-server` whose child IS `posh … attach dev`.)
- [ ] The session behaves identically to the legacy path: typing, repaint,
      scrollback, the `Ctrl-^` palette, and exit-status propagation all work.
- [ ] Agent forwarding through the relay (FDR 0004, unchanged): with a local
      agent, inside the session `echo $SSH_AUTH_SOCK` points at `<base>/agent/sock`
      and `ssh-add -l` lists your local fingerprint; a real `ssh -T git@github.com`
      / `git ls-remote` authenticates over the forwarded key. (The relay TERMINATES
      the agent caps; the daemon Init carries none.)
- [ ] Roam under the relay: suspend the laptop / switch networks mid-session —
      typing resumes and the screen stays converged after the RTO retransmit.
- [ ] Rollback lever — `POSH_RELAY=0 $P otherhost:dev`: forces the LEGACY
      bootstrap (`posh-server new -- posh … attach dev`); the process table now
      shows the inner `posh attach` child. Behaviour is unchanged from pre-relay.
- [ ] Auto-fallback: against a default (frames-off) remote daemon, a plain
      `$P otherhost:dev` still works — the relay sees the daemon's `Tag::Output`
      first record and transparently runs the legacy inner-attach server, reusing
      the same UDP connection (the process table then shows the inner
      `posh attach`, as in the `POSH_RELAY=0` case). No visible difference to the
      user; confirm typing/repaint/exit-status all work.
- [ ] `POSH_RELAY=0` on the same session another time still interoperates —
      relay and legacy bootstraps are negotiation-compatible against either daemon.

## 7. Local TCP port forwarding (FDR 0023)

What the automated tests do NOT cover: a real ssh bootstrap to a second host
and a real network change. Both machines need a posh that has `-L` (the client
says so by name if the remote does not). Prereq on `otherhost`: something
listening on its loopback. One line does it, in a shell there:

```sh
python3 -m http.server 5173 --bind 127.0.0.1     # on otherhost; any loopback service works
```

Then on the machine you are sitting at:

```sh
$P -N -L 5173:127.0.0.1:5173 otherhost           # stays in the foreground; Ctrl-C ends it
# expect:  posh: forwarding 127.0.0.1:5173 -> 127.0.0.1:5173 on otherhost
curl -sS http://127.0.0.1:5173/ | head -3        # in a second shell
$P mux ls --raw                                  # the endpoint's line
```

- [ ] `curl` prints the directory listing that `otherhost` serves.
- [ ] The `mux ls --raw` line for `otherhost` shows `holds=1 forwards=1` and
      `refs=0`: the forward holds the endpoint and takes no session ref, so
      agent forwarding is off while only `-N` runs.
- [ ] Roam: switch networks (toggle wifi/VPN) with `-N` still running, then
      `curl` again. It answers, with no restart. A download in progress may
      pause for up to three seconds first.
- [ ] Long outage: suspend the laptop for two minutes, resume, `curl` again.
      The first request may wait while the endpoint reconnects (`mux ls`
      shows `state=reconnecting`, then `connected`), then answers.
- [ ] Dead target: `$P -N -L 5174:127.0.0.1:59999 otherhost` (nothing listens
      on 59999 there), then `curl http://127.0.0.1:5174/`. `curl` fails at once
      and the `-N` terminal prints `posh: forward 127.0.0.1:5174: the remote
      host says: could not connect to 127.0.0.1:59999: Connection refused …`. The
      first forward still answers.
- [ ] Taken port: run the same `-N -L 5173:…` twice. The second prints
      `cannot listen on 127.0.0.1:5173: Address already in use …` and
      `no forwards were set up`, and exits non-zero. The first is untouched.
- [ ] With a session: `$P -L 5173:127.0.0.1:5173 otherhost:dev`. `curl` works
      while the viewport is open and the terminal stays responsive during a
      large download; once the viewport has ended (`Ctrl-^ .`) `curl` gets
      connection refused.
- [ ] Kill switch: with `POSH_TCP_FORWARD=0` in the environment a
      non-interactive ssh command sees on `otherhost`, and after its endpoint
      has restarted, `-N -L …` fails with `does not offer TCP forwarding`.

## Known gaps — do not file as new bugs

None currently. The Wave D/E gaps that used to live here — wheel scroll
(#28), remote suspend (#30), BEL/OSC 52 forwarding (#27), kitty graphics
over remote (#29), connect diagnostics (#31) — were all fixed as of
2026-06-10 ([#34](https://code.linenisgreat.com/posh/issues/34)). A
failure in any of those areas is a regression: file it.

For a guided capability pass (instead of ad-hoc probes), run
[posht](posht.md): `just run-posht` locally, `just run-posht <host>`
through the whole posh pipeline.
