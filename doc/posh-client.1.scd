posh-client(1)

# NAME

posh-client - local endpoint of a posh roaming session

# SYNOPSIS

*posh client* [*-4*|*-6*] _host_ _port_

# DESCRIPTION

*posh-client* is the local half of a posh roaming connection (the
mosh-client analog). It connects to a *posh-server*(1) over the
encrypted UDP transport, renders the server's screen state, echoes
keystrokes speculatively (local prediction), and reconnects
automatically across IP changes and sleep/resume.

It is reached as the *client* subcommand of *posh*(1). Users rarely
invoke it directly: *posh* _host_*:*_session_ and
*posh start --ephemeral* _host_ run the ssh bootstrap, which starts a
*posh-server*(1) on the host and then launches this client against the
reported address.

When the remote *posh-server*(1)'s organic wedge watchdog detects a session
stall — its terminal advanced but no frame was produced for longer than the
stall threshold (see _POSH_WEDGE_CAPTURE_ in *posh-server*(1)) — it signals
that on the wire and the client raises a sticky one-line banner over the
session: _session stall detected - captured to server log_. The banner is
sticky so a fast self-recovery does not rob you of the notice; it is dismissed
by the next keystroke.

The outer terminal's title follows the session: a title the session's shell
or program sets (OSC 0/1/2) is re-asserted on attach and on every full
repaint, and changes — including a deliberate clear — propagate on the next
paint. A session that has set no title of its own is shown as
_host_*:*_session_ (the host as typed, minus any user and domain; this
machine's hostname for a local attach; an auto-generated UUID session name
abbreviated to its first eight hex digits), followed by _·_ and the
session's foreground process when the daemon reports it (RFC 0013 §5, the
same label *posh list* shows — _flac:ff9fe216 · clown_), so attaching to,
or switching into, an untitled session never leaves the previous title
standing.

# OPTIONS

*-4*, *-6*
	Force IPv4 or IPv6 when resolving _host_. The default chooses
	automatically.

# KEYS

*Ctrl-^*
	Open the command palette — the escape menu. It lists every client-local
	escape command: switch session (the reachable-session picker, FDR 0016;
	every switch pushes the session it leaves on a per-viewport stack, and
	kills nothing), back to the previous session (offered while that stack
	has a top; a session that ends or is lost while it is the top pops back
	on its own, and the restored session gets a must-dismiss notice showing
	the stack with what left it struck through — dismissed with esc, q or
	enter and by nothing else, so a keystroke meant for the shell is not
	swallowed; if the pop's own target is gone it keeps popping and reports
	the whole chain at once — a quit or detach never pops; with nothing to
	go back to, a killed, signaled, or lost session is named on stderr),
	the predictive-echo models (_adaptive_, _optimistic_,
	_always_, _never_, plus the evolved-predictor pilot's _controller_ and
		_from-scratch_, RFC 0007), the client *and* server debug-logging toggles
	(_POSH_DEBUG_LOG_; the server toggle rides the transport), *Push shell*
	(FDR 0020: the session's daemon runs the _POSH_ESCAPE_CMD_ command as a new
	anonymous session in the session's directory and pushes this viewport onto
	it; offered only when the daemon offers it, over a local attach or an M2
	session channel) or, where it is not offered, *Shell out* (the FDR 0008
	overlay on the server, the same command) — never both, reset & resync, dump wedge
	forensics, show wedge debug info (an on-screen transport-state summary,
	readable even while the session is frozen, plus a full dump to the
	diagnostic sink), show connection health (the transport-liveness view behind
	the "Last contact" banner — the age since the last frame, whether the banner
	is showing and its threshold, frame-arrival counts by kind including
	heartbeats, the largest inter-arrival gap and how many gaps crossed the
	banner threshold, and SRTT/RTO/send-interval — for diagnosing a *disconnect*
	that a healthy link should not have reported), show echo prediction stats (the local-echo outcome
	gauges; the keystroke→paint latency of the local-echo hot path — how many
	keystrokes were painted locally, the last/average/worst microseconds from
	the stdin read to the tty write, the predict/compose/write split, how many
	keystrokes painted nothing, and a bucketed distribution — plus, for the evolved GP models, the live evolution state — RFC
	0007: generations, population and fitness-window sizes, the champion's
	rank/size and whether it or the adaptive shadow is displayed, and the
	champion hyphence-doc record under
	_$XDG_DATA_HOME/posh/predict/champions/_), show or hide the live debug
	banner (a reverse-video line or two under the connection banner with the
	smoothed RTT / RTO / send interval and last-heard age, the echo model and
	render style, the prediction gauges, the keystroke→paint record, the
	event-loop wake rate, and the frame / apply counters, refreshed four times
	a second; _POSH_DEBUG_BANNER=1_ starts with it up), show agent-forwarding debug info (the
		SSH agent-forwarding state on both the client and server ends, FDR 0004), start or stop viewport recording (FDR 0018), suspend the client, and quit. Type to filter, arrows to
	choose, Enter to run, Esc to
	dismiss. Rendered by the *posh-palette* helper over a JSON-RPC control
	channel; the session greys behind it.

	If that helper cannot be launched, *Ctrl-^* instead arms a one-shot
	fallback: *Ctrl-^* then *.* quits, and *Ctrl-^* then *Ctrl-^* (or *^*)
	sends a literal *Ctrl-^* to the remote.

	*Start recording* (FDR 0018) tees the client viewport — its output, your
	keystrokes, and resizes — to a poshterity _.castx_ named
	_posh-record-<pid>-<unixtime>.castx_, replayable with *poshterity step* /
	*replay*. The file is written by this client, on the *client's* host (the
	machine your terminal is on, not the host a remote session runs on), and
	_<pid>_ is the client's pid. Its directory is resolved from the client's
	environment: _$POSH_DIR_, else _$XDG_RUNTIME_DIR/posh_, else
	_$TMPDIR/posh-<uid>_, else _/tmp/posh-<uid>_. On start and stop it presents
	the path in a copyable, dismissable dialog (the same panel as *About /
	transport info*, whose *Copy* puts the path on the clipboard via OSC 52)
	titled _recording started on <host>_ / _recording saved on <host>_, naming
	the client host; the dialog body is the bare path. The event, host and path
	are also written to the client debug log. It captures keystrokes and the screen
	VERBATIM, so anything secret typed while recording is written to the file —
	record deliberately, and *Stop recording* when done.

# ENVIRONMENT

_POSH_KEY_
	The base64 session key, as printed by *posh-server*(1) in its
	*POSH CONNECT* line. The client reads it from the environment and
	immediately clears the variable, so the key never appears in the
	process's argv (which is world-readable via *ps*(1)). Required.

_POSH_CONNECT_TMOUT_
	Seconds the client waits for the first frame before it gives up on
	a connection (default *15*; *0* waits forever). On a per-invocation
	UDP connection the client then exits with *Timed out waiting for
	server on UDP port N*. On a mux session channel the front door
	instead falls back to a per-invocation connection, which runs a
	second ssh bootstrap with its own window — so on a link that is
	slow but alive, a larger value avoids paying for that second
	bootstrap (docs/plans/2026-11-04-slow-connect-poor-links.md).
	On a mux session channel whose endpoint reported itself connected,
	this limit does not apply: the endpoint's own OPEN retransmit budget
	(about a minute) decides, so a slow but live link is not abandoned.
	See _POSH_MUX_FALLBACK_TMOUT_.

_POSH_MUX_FALLBACK_TMOUT_
	Seconds a mux session channel waits for its first frame before the
	front door falls back to a per-invocation connection, for every
	endpoint state (unset: no limit when the endpoint reported itself
	connected, and _POSH_CONNECT_TMOUT_ otherwise). Set it to *15* to
	restore the fixed limit of earlier builds (posh#284).

_POSH_FAST_ESTABLISH_
	Until the first frame arrives, the client resends its first message
	on the retransmit timeout (at least 500 ms on a mux channel) instead
	of every 3 s, and the mux endpoint sends each session's first OPEN
	twice, 75 ms apart. On by default; *0* (or *false*, *off*, *no*)
	restores single sends and heartbeat-paced resends (posh#284).

_POSH_MUX_EAGER_OPEN_
	The mux endpoint sends a session's newest client message right
	after each OPEN instead of holding it until the remote confirms the
	OPEN, so the first frame arrives one round trip sooner. On by
	default; *0* (or *false*, *off*, *no*) holds messages until the
	confirm (posh#284). Read by the endpoint when it starts, so a
	running endpoint keeps its setting until it exits.

_POSH_PREDICTION_MODEL_
	Local-echo prediction model: _always_ (default), _never_,
	_adaptive_, _experimental_, or _optimistic_. The first four are the
	mosh _MOSH_PREDICTION_DISPLAY_ analog; _optimistic_ (FDR 0006) echoes
	keystrokes immediately and lets the next paint correct them, gated on
	the remote PTY's ECHO flag and alt-screen. _POSH_PREDICTION_ is a
	deprecated alias, honored when _POSH_PREDICTION_MODEL_ is unset.

	The default _always_ paints every keystroke immediately (bypassing the
	gate below), so it does not hide the first keystrokes after Enter and
	never auto-escalates. An explicitly chosen _adaptive_ auto-escalates on a
	slow link (see _POSH_ECHO_ESCALATE_): it hides the first keystrokes after
	Enter or any control key for a full round trip (the tentative-epoch gate),
	which on a slow link is what the user feels, so once the smoothed RTT has
	stayed above 150 ms for 3 s the client switches to _optimistic_ — banner
	_echo: optimistic (auto: slow link)_ — and back to _adaptive_ after the RTT
	has stayed under 80 ms for 15 s (a link that settles between the two
	thresholds stays escalated: optimistic is no worse there, and recovering at
	the escalate threshold would flap). Any explicit model pins the choice and
	disables the escalation — this variable included — except *Echo: adaptive*
	from the palette, which re-arms it.

_POSH_ECHO_ESCALATE_
	The slow-link auto-escalation above, default ON; _0_ (or *false*,
	*off*, *no*) keeps an _adaptive_ viewport un-escalated whatever the RTT
	(the default _always_ never escalates regardless). The palette heading shows the live RTT and the model in effect —
	_rtt 412ms · echo: optimistic (auto)_ while escalated — and *Show echo
	prediction stats* reports the escalation state and thresholds; each
	automatic switch is logged with the outgoing model's outcome counters
	(the FDR 0006 A/B record).

_POSH_PREDICTION_RENDER_
	How predicted cells are painted, independent of the model:
	_lookalike_ (default; draw an unconfirmed cell as a random
	single-width look-alike of its glyph — its case swap, a Greek /
	Cyrillic / Latin-extended homoglyph, or a symbol of the same
	silhouette — re-picked every 150 ms so the text reads right but
	visibly shimmers until the server confirms it, then snaps to the
	real glyph — on a dark-green background while pending; a predicted
	deletion shows a dark-red-background tofu box (glyph-not-found) until
	the erase is confirmed; a cell with no look-alike, such as a space, is
	underlined as _replace_ would), _replace_ (the original look:
	replace the glyph and underline it), or _dim_ (replace the glyph
	and mark it faint). The render style, the show policy, and the
	model are separate experimentation axes: the model decides what is
	predicted and hands the renderer its advice; the renderer decides when
	a prediction appears and how it looks. Above both sits the safety gate:
	nothing is painted while the remote PTY has ECHO off or the alternate
	screen is active — except under the _always_ model, which opts out of the
	gate to paint every keystroke immediately (correcting on the next frame),
	accepting a transient echo of secret input. The palette's *Render:*
	entries switch the style live for the session.

_POSH_PREDICTION_SHOW_
	When the renderer paints what the model holds: _always_ (default) paints
	every prediction the moment the model produces it and marks every
	predicted cell — no round-trip hold on the first keystroke after Enter,
	and under this policy _adaptive_ and _always_ look identical; _advised_
	honors the model's advice — _adaptive_ paints only once its slow-link /
	glitch trigger is up, tentative cells are held until their epoch
	confirms, and cells are marked only when the model flags a slow link
	(mosh's original behavior, now a render choice).

_POSH_PREDICTION_OVERWRITE_
	When set, predictions overwrite the character under the cursor
	instead of inserting.

_POSH_FRAMESYNC_
	Server→client screen-sync codec (experimental, #15): _morph_ opts into
	the incremental path — the server ships a minimal forward escape-delta
	and the client applies it to its existing screen model, instead of
	re-parsing a full screen dump every frame (far cheaper on large/wide
	terminals). Anything else (unset/empty/_dumpdiff_, the default) keeps the
	full-dump path. Negotiated with the server, which falls back to the
	full-dump path for any client that does not request _morph_, so the wire
	is unchanged by default.

_POSH_PACED_
	Paced screen delivery for a remote (mux) attach (FDR 0021, posh#225),
	default on; _0_, _false_, _off_ or _no_ turns it off. When on, the
	session daemon sends this viewport at most one fresh screen per send
	opportunity — once the previous one is acknowledged (or an ack wait has
	passed) — instead of one per PTY read, so under a flood the live screen
	jumps to the latest state rather than replaying every intermediate one,
	and the viewport is never dropped for falling behind. The program in the
	session is never slowed. Read once per attach: a change takes effect on
	the next attach, without restarting the session. No effect on a local
	*posh attach* (unpaced until a later stage) or on a viewport reached
	through the relay (_POSH_MUX_SESSIONS=0_). A paced viewport that also
	advertises _SCROLLBACK2_ (every current one) receives its scrollback as
	windowed, addressed RFC 0009 v2 bodies; _0_ keeps RFC 0002 history as
	well. The *Ctrl-^* palette's *About / transport info* lists it.

_POSH_GRAB_MOUSE_
	_on_/_off_ (default _off_): at a bare prompt the wheel scrolls the
	session's primary-screen scrollback locally (FDR 0005) — instant,
	frozen while scrolled, with a top status-bar indicator. History the
	viewport will never receive is drawn as one dim
	*··· N lines not received ···* row where it belongs, and while the
	session holds rows still on their way a *··· N lines arriving ···* row
	sits above the live screen and the bar counts them down. Any keystroke
	or scrolling back to the bottom resumes the live view. When _on_, the
	wheel is instead translated into arrow keys (the legacy cross-terminal
	scroll normalization, posh#50). Both grab the wheel from the outer
	terminal, costing its click-to-select while active; a session app that
	tracks the mouse itself (vim, tmux) keeps the wheel either way.

_POSH_NO_TERM_INIT_
	Suppress the alternate-screen takeover (set by *posh*(1)'s
	*--no-init*).

_POSH_CRAP_PRESENT_
	Path to the *crap-present* viewport binary that renders the "establishing
	connection" progress while an attach connects. A remote attach takes over
	the alternate screen before anything else and shows its whole establishment
	as a command-palette-style modal overlay (greyed background, centred): this
	progress before and after the ssh bootstrap — the client emits ndjson-crap
	to *crap-present* over a pipe and captures the binary's rendered output off
	a PTY — and, while the bootstrap *ssh* itself runs, that ssh's own terminal:
	its output and any prompt it raises (a first-connect host-key question, a
	password, a second factor) appear inside the modal and are answered by
	typing there; Ctrl-C interrupts it. The modal is dismissed on the first
	frame. Defaults to the *crap-present* found beside the running binary or on
	_PATH_ (the nix package wraps it in); when it is absent the progress panels
	are skipped (the ssh phase still shows). When stdout is not a terminal there
	is no takeover at all: ssh runs with the inherited standard streams and the
	client takes over only once connected, as before.

_POSH_DEBUG_LOG_
	When set to a writable path, the client appends periodic one-line
	performance summaries — smoothed RTT, RTO, send interval, received
	frame counts (full/diff/empty), download bandwidth, prediction
	state, render activity (writes, bytes, idle skips), and per-frame
	compute timing as _avg/max_ microseconds (full-dump re-parse
	_apply_us_ and render _compose_us_; the max is the worst single frame
	in the interval), keystroke→consumed input latency (_input_ms_, the
	lag you feel), the local-echo time-to-paint (_paint_us_ avg/max
	microseconds from the stdin read to the predicted cell's tty write,
	_paints_ in the interval, and the cumulative _unpainted_ keystrokes
	that produced no local paint), and event-loop timing (_loop iters=… busy=…us idle=…us
	busy_pct=…% max_iter_us=…_, the stall / busy-CPU view) — plus _#wedge_
	breadcrumbs and a final line on exit. All timings are windowed per
	interval. Rotated at 5 MB. The on-demand *SIGUSR2* state dump
	(*SIGNALS*) is written to this same sink. Unset disables logging.

_POSH_DEBUG_BANNER_
	_1_ (or *on*, *true*, *yes*): start with the live debug banner up (the
	palette's *Show live debug banner*; see *Ctrl-^* above). Off by default.

_POSH_BASE_HISTORY_
	Controls retained-base apply (*on by default*). A session daemon
	serving a roaming client anchors every unacknowledged frame at the
	last frame it saw acknowledged, so when the application writes faster
	than one round trip the next frame's diff base is behind the client's
	applied frame. The client keeps the screens of its last few applied
	frames and applies such a diff against the matching one — the diff
	from an older base still yields the server's current screen — instead
	of rejecting it, requesting a resync, and repainting from a full
	keyframe on every burst (the sluggish, jagged echo of a busy prompt).
	Set to _0_, _off_, _false_, or _no_ to restore the strict same-base
	rule.

_POSH_WEDGE_WATCHDOG_
	Controls the apply-stall watchdog (*on by default*). If the visible
	model stays frozen past a threshold while diff frames keep arriving —
	the apply-stall signature — the client auto-captures a wedge forensic
	bundle, arms the diagnostic sink, and forces a resync to break the
	stall, once per episode. Forensic bundles contain *raw screen bytes*
	(whatever was on the terminal at capture time) and, like the
	diagnostic log, are created private (mode 0600). The RFC 0006 base-integrity check and the
	auto-escalate on an undecodable diff recover the common cases; this is
	the uniform net over the silent-drop apply paths those miss (a stale or
	base-mismatched frame dropped without recovery, a transport-side
	stall). Set to _0_, _off_, _false_, or _no_ to disable. Setting it
	*explicitly* on also counts as a debug posture (see *SIGNALS*).
	Independent of _POSH_DEBUG_LOG_.

# SIGNALS

*SIGUSR2*
	Append a one-line snapshot of live transport state to the diagnostic
	sink: peer (server) address, last-send age, applied frame number,
	input-outbox base and pending bytes, accumulated scrollback depth,
	smoothed RTT/RTO and send interval, byte counters, prediction gauges,
	terminal size, and the remote echo state. A _paint=_ group carries the
	local-echo time-to-paint record — painted keystrokes, the last/average/
	worst microseconds from the stdin read to the tty write, the
	predict/compose/write phase averages, the unpainted keystroke count, and
	a bucketed distribution — the in-process half of a sluggish echo (the
	network half is _srtt_ and the log's _input_ms_). A trailing _link=_ group carries
	the transport-liveness view behind the "Last contact" banner — whether the
	banner is showing (_late_), the largest frame inter-arrival gap
	(_gap_max_), how many gaps crossed the banner threshold (_late_gaps_), the
	received-frame total, the heartbeat count, and the retransmit count — so a
	*disconnect* a healthy link should not have reported can be told apart from
	a genuinely dead peer. In a debug posture
	(_POSH_DEBUG_LOG_ set, or _POSH_WEDGE_WATCHDOG_ *explicitly* on — its
	default-on state does not count) the client also requests
	the server's own transport state, which then rides each frame and appears
	as a trailing _srv=_ field — the server's pid (so a wedged client maps to
	the exact remote posh-server log), frame number, ack, frames outstanding,
	terminal generation, pty-open flag, and an _agent=_ block: _off_ when the
	server is not forwarding, else its live channel count, the CUMULATIVE
	channels-opened count, symlink health, and the agent stream's
	sent/queued/resent byte totals. Two things read out of that block:
	channels-opened climbing on an idle connection means something is opening
	agent channels nobody asked for, and _resent_ is what cumulative-only
	acknowledgement costs — the unacked tail rides every message until acked.
	*just debug-posh-agent* parses exactly this. This is the far side
	of a wedge that a remote *posh-server*(1) cannot be *SIGUSR2*'d for
	directly: server _num_ climbing while the client's _applied_num_ is frozen
	is an apply-stall, both frozen points at the server or the path. Written
	to _$POSH_DEBUG_LOG_
	when set, otherwise to a per-pid default file
	_<rundir>/posh-client-<pid>.log_ (the same _<rundir>_ resolution as
	*posh-server*(1)). The dump always goes to a file, never the terminal,
	so it never disturbs the live display; like the server's it needs no
	startup flag, so it introspects an already-running client when a
	session has wedged.

	When a visible-frame body is currently being rejected by the apply path
	(an apply-stall: the diff's base matches the applied frame but cannot be
	reconstructed, so the screen freezes), the dump also writes a byte-level
	_forensic bundle_ beside the log — _posh-forensic-client-<pid>-<num>.txt_
	carrying a verdict line, plus _.applied_ and _.diff_ raw bytes for an
	offline diff re-run. The bundle is also written automatically on the first
	such rejection per episode, and on demand via the *Dump wedge forensics*
	palette command.

*SIGWINCH*
	Re-read the terminal size and repaint at the new geometry.

*SIGTERM*, *SIGINT*, *SIGHUP*
	Wind the session down through the normal shutdown handshake,
	restoring the tty.

*SIGCONT*
	Repaint from scratch after the client is resumed; the outer terminal
	state is unknown after *SIGSTOP* or fg.

# SEE ALSO

*posh*(1), *posh-server*(1), *posh*(7), *mosh-client*(1)

# COPYING

posh is free software, licensed under the GNU General Public License
version 3 or later.
