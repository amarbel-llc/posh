posh(1)

# NAME

posh - persistent, roaming terminal sessions

# SYNOPSIS

*posh* [*-g* _GROUP_] _command_ [_args_]...

*posh* _name_

*posh* *:*[_group_/]_session_

*posh* [_user_@]_host_ [*--* _command_...]

*posh* [_user_@]_host_*:*[_group_/]_session_ [*--detach*] [_command_...]

*posh* *-N* *-L* _forward_ [*-L* _forward_]... [_user_@]_host_

# DESCRIPTION

*posh* combines zmx-style local session persistence (a daemon per
session, reached over a Unix socket) with mosh-style roaming remote
sessions (an encrypted UDP transport that survives IP changes and
sleep/resume). A single scp-style namespace addresses everything
attachable; see *posh*(7) for the model.

With no arguments, *posh* lists the sessions in the current group
(equivalent to *posh list*).

A bare first argument that is not a known subcommand is resolved as an
attach target by the grammar in _TARGET GRAMMAR_ below.

# TARGET GRAMMAR

The first non-option argument resolves to one of four targets (RFC
0001 §1; the first rule that matches wins, and resolution never
errors — a malformed namespace form falls back to a plain host or
local-session name):

_name_
	A bare word with no _@_, _._, or _:_ is a *local session*:
	attach to it (strict — errors if absent; *start* / *ph* create).
	Shorthand for *posh attach* _name_.

*:*_session_, *:*_group_/_session_
	A leading colon is an *explicit local* session, optionally
	group-qualified.

\[_user_@]_host_
	An ssh destination (contains _@_ or _._, or is a bracketed IPv6
	literal, or has a trailing colon). Durable sessions are the
	default (FDR 0011), so the bare form *errors* with the host's
	session list and the new forms — it no longer spawns an ephemeral
	roaming shell. The throwaway shell survives behind the explicit
	*start --ephemeral* opt-out; the host-scoped interactive picker is
	*ph* _host_*:* (FDR 0016).

\[_user_@]_host_*:*[_group_/]_session_ [*--detach*] [_command_...]
	A *persistent session on a remote host*, transported over the
	roaming UDP connection: attach-or-create just like a local
	session. Persistence lives in the remote session daemon, so the
	transport survives roaming and the session survives detach. Use
	brackets for IPv6 hosts: *[fe80::1]:dev*. The group resolves from
	the target (_group_/) when given, else *-g*/_$POSH_GROUP_, so
	*posh -g* _g_ _host_*:*_session_ and *posh* _host_*:*_g_*/*_session_
	are equivalent.

	A leading *--detach* requests a *detached spawn*: create the
	session on the host (running _command_, default _$SHELL_) and
	return promptly, *without* attaching or standing up the roaming
	transport — the remote analog of *attach* _name_ *--detach*. The
	session keeps running as a daemon on the host; a later
	*posh* _host_*:*[_group_/]_session_ attaches to that same session.
	This is the fire-and-return primitive a remote session manager
	maps onto. Agent forwarding (FDR 0004) rides the later foreground
	attach, not the spawn.

# THE ph FRONT-DOOR

*ph* is a terse front-door for *start* and *attach*, installed as a
sibling command (FDR 0015). Unlike posh's grammar, *ph* treats the colon
as the *sole* local-vs-host discriminator — a bare word is *always* a
local session.

*ph* _name_
	Create-or-attach the local session _name_ — routes to *start* when
	it is absent, *attach* when it is live.

*ph* _host_*:*_session_
	Create-or-attach _session_ on _host_.

*ph* *:+*
	Create a new auto-id local session (see *start*).

*ph* _host_*:+*
	Create a new auto-id session on _host_ (first free _s-N_).

*ph*, *ph* _host_*:*
	Open the session picker (FDR 0016): a filterable table of the
	reachable sessions — this machine plus every host with a live mux
	endpoint, or _host_ alone — labelled by activity, host, and status,
	with a *+ create new session…* row per host. Selecting a row attaches
	as typing its target would. Drawn by the *posh-palette* renderer
	(the command palette's, RFC 0005); off a terminal the picker never
	launches and the command errors with the candidate targets.

	The same renderer is the in-session *Switch session…* palette
	command, and a switch stacks the session it leaves, so the palette's
	first row becomes *Back to* _session_ (FDR 0016). A switch never kills
	the session it leaves: it stays running detached, and *Back* returns
	to it. Sessions a viewport leaves behind on the way out of posh keep
	running; kill one with *posh kill* when you are done with it.

# GLOBAL OPTIONS

*-g*, *--group* _GROUP_
	Session group (default: _default_, or _$POSH_GROUP_). Each group
	is a subdirectory of the socket directory.

*--no-init*
	Do not take over the terminal's alternate screen on
	attach/connect (mosh *--no-init* parity; also _$POSH_NO_TERM_INIT_).
	The takeover sequences normally come from terminfo _smcup_/_rmcup_
	for _$TERM_, falling back to DECSET 1049 when no database entry is
	found; a terminal whose entry defines no alternate screen is never
	taken over. See *posh*(7) and FDR 0002.

*-A*, *--forward-agent*
	Explicitly enable SSH agent forwarding for a roaming connection
	(both *posh* _host_ and *posh* _host_*:*_session_). The source
	socket resolves _$POSH_FORWARD_AGENT_ (when it names a path), then
	_$SSH_AUTH_SOCK_; *-A* overrides a _$POSH_FORWARD_AGENT_=*no*
	opt-out. Unlike the best-effort default, when neither resolves to a
	usable agent *-A* warns loudly and forwarding stays off, rather than
	passing silently. See FDR 0004.

*--forward-agent*=_PATH_
	Forward _PATH_ instead of _$SSH_AUTH_SOCK_ (a second agent,
	*gpg-agent*'s ssh socket, etc.). The path lives only in the local
	client; nothing about it reaches the wire or the remote host.

*-a*, *--no-forward-agent*
	Disable agent forwarding for this connection (the per-connection
	opt-out; _$POSH_FORWARD_AGENT_=*no* is the profile-level switch).

Agent forwarding is *on by default* on a roaming connection whenever a
usable _$SSH_AUTH_SOCK_ exists; with none, posh proceeds without it. On
the remote host the forwarded agent is reachable at the stable
_$SSH_AUTH_SOCK_=_<session-dir>/agent/sock_, valid across
detach/reattach. This diverges from OpenSSH's opt-in default — posh
targets are overwhelmingly your own hosts; the trust model is otherwise
identical to *ssh -A*, so prefer confirm-constrained keys (*ssh-add -c*)
for hosts you do not fully trust. A *-a*/*-A* after *start --ephemeral*
is the real *ssh* flag on the bootstrap, not posh forwarding.

*-L* \[_bind_address_*:*]_port_*:*_host_*:*_hostport_
	Forward a local TCP port, as *ssh -L* does (FDR 0023): listen on
	_port_ on this machine and carry every connection, over the roaming
	connection to the target host, to _host_*:*_hostport_ as the
	*remote* host reaches it. So _host_ *127.0.0.1* is the remote
	host's loopback. Repeatable. The grammar is OpenSSH's; write an IPv6
	address in brackets (*[::1]:8080:[::1]:80*).

	Without _bind_address_ (or with *localhost*) the listener binds
	*127.0.0.1* only. An explicit address binds there; an empty one or
	an asterisk binds every address, which lets other machines on your
	network reach the remote service through you. posh never listens
	beyond loopback unless the value says so.

	The forwards belong to the invocation that asked for them. With a
	_host_*:*_session_ target they last for the life of that viewport
	(detach ends them); with *-N* until it is interrupted. They cannot
	be combined with *--detach*.

	Setting up is all or nothing. If any listener cannot be bound (the
	port is in use), *posh* names that address, says that no forwards
	were set up, and exits non-zero without attaching. The same holds
	when the remote *posh-server* does not offer forwarding: it is too
	old, or its host set _POSH_TCP_FORWARD=0_ (see *posh-server*(1)).
	The error names the remote's build.

	A connection whose remote target cannot be reached (nothing listens
	on _hostport_) is closed, with a message naming the target. Only
	that connection is affected: the forward keeps listening, and other
	forwards and the session carry on. Under *-N* the message goes to
	standard error. In a session it is printed when *posh* exits and
	written to the endpoint's log (_<socket-dir>/mux/<key>.log_) at
	once.

	What survives: a change of network (roaming) keeps every forwarded
	connection, open ones included. A download in progress may pause for
	up to three seconds after the change, until the client's next
	keepalive tells the server the new address. If the remote end is
	lost for good (it gives up after 60 seconds without hearing the
	client, as after a long sleep), the endpoint reconnects by itself:
	connections that were open are closed, the listeners stay, and a
	connection made while it reconnects waits and then goes through.

	Limits: local forwards only (no *-R*, no *-D*, no UDP or Unix
	sockets); at most 64 forwarded connections at once per destination;
	throughput is sized for a development server's pages, not bulk
	transfer. Forwarding needs the mux endpoint, so it is an error under
	_POSH_MUX=0_.

*-N*
	No session: set up the *-L* forwards and stay in the foreground
	until interrupted (Ctrl-C). The target is a host. While only *-N*
	invocations hold a destination's endpoint, its agent forwarding is
	*off*: a forward left running does not expose your SSH agent to the
	remote host with no terminal attached. *-A* does not change that.

# SESSION COMMANDS

Local persistence over Unix sockets.

*attach* [*--detach*] [*--create*] [*--kind* *anonymous*|*named*] _name_ [*--*] [_command_...] (alias: *a*)
	Attach to an *existing* session; errors if it is absent (use *start*,
	or *--create*). With *--create*, create-or-attach (running _command_,
	default _$SHELL_, when created). With *--detach*, ensure the session
	exists, print status, and exit without attaching. *--kind* sets the
	kind a create makes (see *start*; default _named_, since the caller
	chose the name) — it matters only with *--create*, a live session
	keeps its own, and on a _host_*:*_session_ target it is currently
	parsed and ignored. A *--* ends option
	parsing so _command_ is taken literally. Detach key: *Ctrl-\\*.
	Inside a session (_$POSH_SESSION_ set) this is the in-place
	*switch* (FDR 0012): the viewport you typed it in re-homes onto
	_name_ instead of nesting a second posh layer, under the same
	strict/*--create* contract (*--create* creates _name_ first, then
	switches; the previous session keeps running, detached).
	A _host_*:*_session_-shaped _name_ attaches the *remote* session
	over the roaming transport with the same strict contract (the
	host's session list is probed first; *--create*/*--detach* skip
	the probe and create-or-attach/ensure). Any other _name_ — dotted
	words included — is a *literal local* session name (the RFC 0001
	escape hatch for names the namespace grammar shadows).

*start* [*--detach*] [*--kind* *anonymous*|*named*] [_target_] [*--*] [_command_...] (alias: *s*)
	Create a durable session (running _command_, default _$SHELL_) and
	attach. Unlike *attach* this is strict: it errors if a named session
	already exists (use *attach*). With no _target_ (or *:+*), create a
	new auto-id session (_s-1_, _s-2_, ...), selected later by its
	activity label. Remote targets work the same way: _host_*:*_name_
	creates a named session on _host_ (strict — the host's session list
	is probed first, and an existing name errors), while _host_*:* or
	_host_*:+* creates a remote auto-id session (first free _s-N_ — the
	host picks it itself, answered by the *POSH START* handshake below;
	a host too old for *--kind* or the handshake falls back to the
	list-then-attach probe). Like every posh-over-ssh spawn, the remote
	create forwards the client's _$TERM_ and _$COLORTERM_ (with
	_$LANG_/_$LC_\*_) so the session shell is born with the terminal
	the client is on; a session created without one gets a TERM
	resolved against the host's terminfo database rather than none.
	Every session has a *kind* — _anonymous_, _named_, or the reserved
	_system_ — stated at create time and held by the daemon for the
	session's life; it is never derived from the name, and a daemon
	predating it reads _unknown_. *--kind* overrides the kind derived
	from the target: an auto-id target (*:+*, _host_*:+*, no target) is
	_anonymous_, a named one _named_; _system_ is not creatable.
	With *--detach*, ensure-and-return, idempotent like
	*attach --detach*. Inside a session, a local *start* creates the
	session and then *switches* the issuing viewport onto it (FDR
	0012; no nesting). That is *push-cmd* (FDR 0020): *posh start --*
	_command_ runs _command_ as a new anonymous session in the caller's
	directory and pushes the viewport onto it; when it exits the viewport
	pops back with a notice naming its status. *--detach* creates without
	moving. With *--ephemeral* (first argument), a
	non-durable throwaway roaming shell instead — see REMOTE
	COMMANDS below.

	*Handshake.* With _$POSH_HANDSHAKE_ set (*1*, *true*, *on*, or
	*yes*), *start --detach* and *attach --detach* print one line on
	stdout, before the usual _session "NAME" created_ / _already exists_
	prose:

	```
	POSH START 1 <name> <kind>
	```

	where _1_ is the line's version, followed by the session name and
	its kind; a later version appends fields after these, never reorders
	them. For a session that already existed the kind is the *live* one
	its daemon reports (_unknown_ from an older daemon); when the daemon
	cannot be probed no line is printed. The same family as the
	*POSH CONNECT* / *POSH IP* lines of *posh-server*(1): a script reads
	the *POSH* line and ignores the prose. *ph* _host_*:+* is the
	consumer — it runs *start --detach --kind anonymous* over ssh with
	the variable set, reads the name, then attaches.

*list* [*--short*] [*-j*|*--json*] [*--complete*] [*-w*|*--watch* [*--interval* _N_]] [*--include-system-sessions*] (aliases: *ls*, *l*)
	List sessions in the group. When stdout is a terminal the default
	output is a four-column table (posh#215): NAME (a dim _(anon)_ after
	an anonymous session's name); STATUS (a state-colored dot — attached,
	detached, or stale — then the attached client count, a dim _old build_
	_<sha>_ when the session's daemon runs a different posh build than the
	one listing it (a daemon keeps the code it was started with across
	upgrades; restart the session to pick up the new build), and
	_(current)_ for the session you are in); CWD (where the session is now, resolved
	by the ADR 0008 cascade, followed by a dim _← start dir_ only when it
	has moved away from where it was started); and ACTIVITY (the RFC 0013
	§5 activity label, else the launch command, followed by a dim _· echo_
	summary of the first attached client's echo model, control, and rtt
	when one reports it — see *status*). System sessions are left out of
	that table unless *--include-system-sessions* is given. When piped,
	the default output is instead one field per column, tab-separated,
	for scripts: NAME, STATUS, PID, CLIENTS, KIND (_anonymous_, _named_,
	_system_, or empty for a daemon that predates the kind), CWD, STARTED
	IN, ACTIVITY, ECHO, BUILD (the daemon's _<version>+<sha>_, empty for
	a daemon without a status socket) — system sessions included. On a
	terminal, _NO_COLOR_ (honoured by *mesa*) keeps the same table and drops
	only the colour; _TERM=dumb_ gets the plain tab-separated output above,
	with no escape sequences at all, even though stdout is a terminal (with
	both set, _TERM=dumb_ wins). The mux endpoints have
	their own table, *mux ls*, which follows the same rules. *--short* prints names only; *--json*
	prints a machine-readable array, each row carrying a _kind_ field
	(_anonymous_, _named_, or _system_; omitted when unknown), _cwd_ (the
	start directory) and _cwd_now_ (the current one; omitted when
	unknown), and _build_ with _stale_ (whether it differs from the
	listing posh's build; both omitted when unknown — for *list*
	_host_*:* the remote judges against its own build); *--complete* prints
	_name_<TAB>_summary_ lines (the RFC 0013 §5 activity label,
	else the launch command) for shell completion — the *ph* fish
	completion renders the summary as each candidate's description.
	All three stay session-only (scripts and the completion probe
	parse them). *--watch*
	re-renders the table every _N_ seconds (*--interval*,
	default 2) in the alternate screen: *q* (or Ctrl-C) quits, *r*
	refreshes immediately; a resize is picked up on the next
	render. *posh list* _host_*:* lists sessions on a remote host
	(over a *BatchMode* ssh) through the *same styled table* as the
	local listing — the remote's *--json* is fetched and re-rendered
	locally, each NAME the full host-prefixed target so a row pastes
	back in. With *--short* it stays one pasteable name per line
	(what completion parses); with *--json* the remote's own JSON
	passes through verbatim (names unprefixed). *posh -g* _group_
	*list* _host_*:* scopes the remote listing to _group_, and each
	name pastes back as _host_*:*_group_*/*_name_; the default group
	is unprefixed. *--watch* is local-only.

*run* _name_ [*--*] _command_... (alias: *r*)
	Send a command to a session (created if needed) without
	attaching. Reads the command from stdin when no arguments are
	given.

*fork* (alias: *f*)
	Retired (FDR 0020): exits with an error naming the replacement.
	Inside a session, *posh start --* _command_ runs _command_ as a new
	session in your directory and pushes the viewport onto it.

*detach* [_name_] (alias: *d*)
	Detach all clients from the named session, or from the current
	session (_$POSH_SESSION_) when no name is given.

*detach-all* (alias: *da*)
	Detach all clients from all sessions in the group.

*modal* [_name_] [*--timeout* _SECS_] [*--title* _TEXT_] [*--body* _TEXT_] [*--on-dismiss* _cancel_|_hide_] [*--id* _ID_]
*modal* *--probe* [_name_]
	EXPERIMENTAL, opt-in: off unless the session's daemon was created
	with *POSH_APP_MODAL=1*, and the attached viewer was started with it
	too. Ask the session's daemon to raise a restart countdown on its
	attached local viewers and wait for the single answer, printed as one
	JSON line (_name_ defaults to _$POSH_SESSION_). Each viewer shows a
	banner on row 1; *Ctrl-^* opens the countdown view with
	_Cancel restart_ and _Restart now_. The daemon owns the clock
	(default 30 s), the first answer wins, one modal runs at a time, and
	with no capable viewer attached it answers _no-viewer_ at once.
	_Esc_ takes *--on-dismiss* (default _cancel_; _hide_ only hides the
	view). *--probe* reports how many viewers could show one. Exit status:
	0 proceed (timeout, _Restart now_, no viewer), 10 cancelled, 11 busy,
	12 invalid request, 13 not enabled in that daemon. Like every daemon
	command it is refused from an agent-scope cgroup when *POSH_CONFINE*
	is on. Roaming and relayed viewers are never offered it.

*status* [_name_] [*--viewport* [_pid_]] (alias: *st*)
	Print the session's status response (RFC 0014 §4.2): a session
	line — daemon build, pid, frames gate, the PTY's ECHO flag, alt-screen,
	client count, activity label, and the current directory with the
	cascade step that found it (_cwd=_, _cwd_source=_: _kernel_, _osc7_,
	_start_ or _home_) — then one line per attached client with
	its build, echo model in effect, control (_auto_, _auto-escalated_,
	_pinned-env_, _pinned-palette_, _gate-off_), rtt, codec, gates,
	escalation thresholds, and prediction outcome counters. A client
	attached through a relay shows the roaming client as the origin and
	the relay as _via=relay_. With no _name_ the enclosing session
	(_$POSH_SESSION_) is read — from inside a session this answers "which
	echo mode is the terminal I am viewed through actually in". A roaming
	server that owns its PTY directly (no session daemon) has no name: address
	it as _remote-_++_pid_ (the _session=_ value it reports) or a bare _pid_,
	which reads its socket under the base directory's _remote/_. A daemon
	that predates RFC 0014 has no status socket and reports _stale_; a
	client that reported nothing renders _echo=unknown_, distinct from
	_echo=none_ (a client that reported it has no predictor).

	*--viewport* _pid_ reads a *viewport* instead of a session — a
	front-door *posh* process's own history, which no daemon holds
	(RFC 0014 §6): a _viewport_ line with the session it is attached to,
	that session's kind (_anonymous_, _named_, _system_, or _unknown_;
	_anonymous_create=1_ marks a kind the viewport inferred from having
	created the session itself, against a daemon that predates the kind),
	one _stack_ line per session it switched away from and can go *Back*
	to (FDR 0016; bottom first, _depth=1_ the oldest), and one _overlay_
	line per renderer view showing over the session (_palette_, _picker_,
	or _leave_). A viewport binds
	_<base>/viewports/<pid>.status.sock_ on its first attach — never a
	listing command — and removes it at exit. Fields are _key=value_ by
	prefix; a target may contain spaces (a line break in a session name
	is flattened to a space), so read a value up to the next known key,
	not the next space. Without a _pid_, *--viewport* reaps the sockets
	of dead viewports and prints the live viewport pids, one per line.

*kill* [*--unless-attached*] _name_... (alias: *k*)
	Kill a session, its shell, and all attached clients. Accepts several
	names, killing each in turn — best-effort, so a missing or unresponsive
	session is reported after the rest have been tried rather than sparing
	them. With *--unless-attached* a session that still has attached clients
	is kept and reported (_kept session NAME: N client(s) attached_) — the
	non-forced cleanup the session switcher (FDR 0016) runs on the
	session a viewport is leaving; its forced form is a plain *kill*.

*groups* (alias: *gs*)
	List session groups that contain sessions.

*history* _name_ [*--vt*] (alias: *hi*)
	Print the session's scrollback. Plain text by default; *--vt*
	emits the escape stream that reconstructs the screen with
	attributes.

*completions* _shell_ (alias: *c*)
	Print the completion script for _bash_, _zsh_, or _fish_. The
	nix package also installs these into the shells' vendor
	completion directories, so an installed *posh* tab-completes
	(session names for *attach* and the bare target position,
	remote _host_*:* sessions, ssh hosts) without manual sourcing.

*version* (aliases: *v*, *-V*, *--version*)
	Print the build identity as _posh_ _VERSION_*+*_SHA_ on one line
	and exit 0. The _VERSION_ alone does not identify a build; the
	_SHA_ suffix is SemVer build metadata (equality, no ordering).

*mux* *ls* [*--raw*]
	The mux endpoints on this host as a table (the same styled
	*mesa* table as *list*; plain tab-separated lines when piped),
	one row per per-destination daemon this host dials (ROLE
	_client_) and one per mux-peer status socket it serves for
	another machine's forwarded agents (ROLE _served_, RFC 0013 §4).
	The STATUS dot is the probe verdict — _live_; _stale_, a socket
	whose daemon died without unlinking; _old-generation_, a
	pre-upgrade daemon still serving its old protocol generation —
	and the columns are STATE (_connected_, or _reconnecting_ while
	the daemon re-establishes a wire it has judged dead; _serving_
	for a served peer), SELF (the build the long-lived daemon
	actually runs, which a binary upgrade on disk does not change;
	blank on a pre-self-ident daemon, which is itself the "stale
	daemon" verdict), REMOTE (the remote endpoint's build, learned
	over the heartbeat identity exchange — _unknown_ against a
	pre-RFC-0013 remote, and again during a reconnect until the new
	wire answers), PEER, HEARD (last-heard age), CHANNELS (agent
	channels / M2 session channels riding the wire — a zero session
	count while named-session attaches ran means every one fell
	back to its own per-connection transport, or was a bare-host
	shell, which never rides the mux), REFS, and LINGER. A key
	under the table (dim on a terminal; plain trailing lines on a
	pipe) restates what SELF, REMOTE, and CHANNELS mean.
	*--raw* prints each daemon's verbatim status one-liner instead
	(every field, including _agent=_ — the local agent socket the
	endpoint forwards, or _none_ for a session-only endpoint, which
	carries M2 session channels and answers every agent request with
	a refusal; the table has no column for it, and _channels=0_
	alone cannot tell it from an idle agent endpoint — and the
	congestion summary: cwnd, cuts,
	deepest backoff streak) — the daily health check for the
	_$POSH_MUX_SESSIONS_ default-on rollout and the grep target for
	a soak. Probing rides the observer path — no
	session ref is taken and the endpoint's linger clock is
	untouched. The complement
	is the fallback breadcrumb: every "falling back to a
	per-invocation connection" warning is also written to the debug
	log (tag _mux-fallback_) when a sink is armed, so a soak's
	fallback count is one grep. The daemon also keeps an always-on
	log beside its socket (_<base>/mux/<key>.log_): session-ref
	transitions (which invocations hold it alive, and when agent
	service stopped), wire receive errors, the wire-liveness edges
	(probe verdicts, resume gaps, each reconnect attempt and the
	reconnected line), and, on *SIGUSR2*, the same status line
	*mux ls* prints. A silent wire is judged by a positive probe,
	not by socket errors or heard age: after 15 s of silence each
	heartbeat re-requests the remote identity, and 10 s unanswered
	condemns the wire — the daemon then reconnects on a capped
	backoff for as long as invocations hold refs, so agent
	forwarding survives remote loss, network outages, and
	suspend/resume without a new session. A resume from suspend is
	detected directly (wall clock racing the monotonic clock) and
	skips straight to reconnecting when the gap exceeds the
	remote's 60 s peer timeout. The log also has one line each time
	agent service turns on or off, with the reason
	(_agent service off: no posh session to this host is open_), and
	*--raw* shows it as _agent_service=on_, _off-no-session_ or
	_off-no-agent_. The same state rides every heartbeat, so the host
	knows why it is refused (see *agent status*). The KEEP column (and
	_keep=_ in *--raw*) shows when an *agent keep* ends.

*agent* *status* (alias: *agent st*)
	Run on a host a client forwards its agent to. Prints one line —
	_posh agent: ok: ..._ or _posh agent: FAIL: ..._ — naming why the
	forwarded agent does or does not work here now, and when a request
	was last served: it works; no posh session to this host is open on
	the client (the agent is served only while one is, or an *agent
	keep* lasts, and a minute after the last one closes the endpoint
	exits and _agent/sock_ is refused — this is by design); the client
	forwards no agent; another endpoint holds _agent/sock_ and cannot
	serve while one could; the
	link to the client was lost while it was serving; there is no posh
	agent endpoint at all; or posh's agent works but _$SSH_AUTH_SOCK_
	names something that fails. The cause is still named after the
	endpoint has exited: each endpoint keeps a small state record
	(_agent/<stem>.state_) beside its socket. Exit status 0 when it
	works, 1 otherwise.

*agent* *keep* [_user_*@*]_host_ [_DURATION_|*off*]
	Run on the client. Keeps your agent served on _host_ with no window
	open, so work left running there can still sign, for _DURATION_
	from now: one or more number-unit pairs, units *s*, *m*, *h*, *d*
	(_90m_, _8h_, _1h30m_); a bare number is refused. The default is
	8 h, the most 7 d. It prints when the keep ends. Running it again
	replaces the end; *off* ends it now, and never starts an endpoint.
	While it lasts, any process on _host_ that can reach _agent/sock_
	can ask your agent to sign, exactly as while a window is open. The
	keep is a state of the mux endpoint: it is set on every endpoint
	running for _host_ (one an attach with *-4* started included), and
	if none is running the default one is started here, in the
	foreground, so a host-key or password prompt is answered (with no
	agent to forward it refuses first). It ends with the endpoint (a
	reboot of this machine ends it), and nothing restores it. It ends
	at the earlier of its wall-clock end and its end on the machine's
	monotonic clock, so neither a sleeping machine nor a clock set back
	stretches it (a clock set forward ends it early). *mux ls* shows it,
	and the endpoint log says when it was set, by which pid, and how it
	ended. *POSH_MUX=0* makes it an error.

# REMOTE COMMANDS

Roaming over encrypted UDP. See *posh-server*(1) and *posh-client*(1)
for the two endpoints; most users never invoke these directly —
*posh* _host_*:*_session_ drives them.

*start --ephemeral* [*-4*|*-6*] [*-a*|*-A*] [*-p* _PORT_[*:*_PORT2_]] [_user_@]_host_ [*--* _command_...]
	The explicit *throwaway roaming shell* (mosh-style: no session
	daemon, dies with the transport) — FDR 0011's non-durable
	opt-out, replacing the retired bare *posh* _host_ and
	*posh ssh* forms with the same flags: start *posh-server new*
	on the host via ssh (forwarding the locale environment — LANG
	and the LC_ variables — and the *-p*/*-4*/*-6* flags), then
	connect to the address the server reports. The remote host
	needs *posh-server*(1) on its non-interactive PATH. Survives
	IP changes and sleep/resume.
	*-a*/*-A* after *--ephemeral* are the real *ssh*(1)
	agent-forwarding flags, passed through verbatim to the
	bootstrap *ssh* connection — not posh's own transport-level
	forwarding (see GLOBAL OPTIONS above), which resolves from the
	global *-a*/*-A* before the subcommand.

*server* [*new*] [*-p* _PORT_[*:*_PORT2_]] [*-4*|*-6*] [*--* _command_...]
	Start a remote server; see *posh-server*(1).

*client* [*-4*|*-6*] _host_ _port_
	Connect to a posh server; see *posh-client*(1).

# ENVIRONMENT

_POSH_DIR_
	Socket directory. Default: _$XDG_RUNTIME_DIR/posh_, then
	_$TMPDIR/posh-<uid>_, then _/tmp/posh-<uid>_.

_POSH_GROUP_
	Default session group (overridden by *-g*).

_POSH_SESSION_
	Set inside a session to its name; read by *detach* and an
	in-session *start* / *attach*.

_POSH_KEY_
	Remote session key, read by *posh client* (never passed on the
	command line). See *posh-client*(1).

_POSH_HANDSHAKE_
	When set (*1*, *true*, *on*, or *yes*), *start --detach* and
	*attach --detach* print the *POSH START 1* _name_ _kind_ handshake
	line on stdout ahead of their status prose (see *start*). Off by
	default; *ph* _host_*:+* sets it on the ssh command it runs.


_POSH_VIEWPORT_STATUS_
	When set to _0_, _off_, _false_, or _no_, a viewport skips binding its
	_<base>/viewports/<pid>.status.sock_ (see *status --viewport*).
	Diagnostic only; nothing depends on the socket. On by default.

_POSH_PREDICTION_MODEL_
	Local-echo prediction model: _always_, _never_, _adaptive_
	(default), _experimental_, or _optimistic_ (FDR 0006: echo
	immediately and correct on the next paint; ECHO/alt-screen gated).
	The default auto-escalates to _optimistic_ on a slow link
	(_POSH_ECHO_ESCALATE_, default on). _POSH_PREDICTION_ is a deprecated
	alias. See *posh-client*(1).

_POSH_ECHO_ESCALATE_
	Slow-link echo escalation (adaptive → optimistic once the RTT holds
	above 150 ms, back under 80 ms), default ON; _0_ opts out. The *Ctrl-^*
	palette heading shows the live RTT and the echo model in effect
	(_rtt 412ms · echo: optimistic (auto)_). See *posh-client*(1).

_POSH_PREDICTION_RENDER_
	How predicted cells are painted, independent of the model:
	_lookalike_ (default; a shimmering look-alike glyph until confirmed),
	_replace_ (underlined), or _dim_ (faint). See *posh-client*(1).

_POSH_PREDICTION_SHOW_
	When predictions are painted: _always_ (default; immediately, every
	cell marked) or _advised_ (honor the model's slow-link / tentative
	advice — mosh's original behavior). See *posh-client*(1).

_POSH_PREDICTION_OVERWRITE_
	When set, predictions overwrite instead of inserting.

_POSH_FRAMESYNC_
	Server→client screen-sync codec (experimental): _morph_ for the
	incremental escape-delta path; the default re-parses a full screen
	dump each frame. See *posh-client*(1).

_POSH_PACED_
	Paced screen delivery for a remote (mux) attach, default on; _0_,
	_false_, _off_ or _no_ turns it off. When on, the session daemon sends
	the viewport at most one fresh screen per send opportunity instead of
	one per PTY read, so under a flood the live screen jumps to the latest
	state. Read per attach: takes effect on the next attach without
	restarting the session. No effect on a local *posh attach* (unpaced
	until a later stage) or a relayed viewport (_POSH_MUX_SESSIONS=0_). Also
	selects addressed RFC 0009 v2 scrollback for the viewport; _0_ keeps RFC
	0002 history. FDR 0021; see *posh-client*(1).

_POSH_GRAB_MOUSE_
	_on_/_off_ (default _off_): when on, the client grabs the wheel on
	the outer terminal at a bare prompt and turns wheel up/down into
	arrow keys, so scrolling behaves the same across terminals. Costs
	the outer terminal's click-to-select while active; apps that grab
	the mouse themselves are unaffected.

_POSH_CONFINE_
	_1_ turns on session confinement (default off, FDR 0022) for the sessions
	this process creates: the session daemon asks the kernel who connected
	(_SO_PEERCRED_, then the peer's cgroup) and refuses a peer that sits in
	an agent scope before it can write the PTY, see the screen or kill the
	session. The refusal is counted in *status* (_confine_refused=_) and
	logged. A peer whose cgroup cannot be determined is refused. Linux only.

_POSH_APP_MODAL_
	_1_, _true_, _on_ or _yes_ turns on the experimental app-presented
	restart countdown (see *modal*; default off, anything else is off). The
	session daemon reads it from the environment of the process that
	created the session (off: every *modal* request is answered _disabled_,
	exit 13), and a local *posh attach* viewer reads it at attach (off: it
	does not offer to show one). Nothing else about a session changes.

_POSH_CONFINE_DENY_CGROUP_
	Colon-separated cgroup-v2 path prefixes (e.g.
	_/user.slice/user-1000.slice/user@1000.service/clown.slice_) that are
	agent scope; a peer inside one is refused. Matches by path segment.

_POSH_CONFINE_ALLOW_CGROUP_
	Optional, colon-separated. When set, a peer must be inside one of these
	cgroups; the deny list still wins. Stronger than deny alone against an
	agent that can start a unit elsewhere through the user manager.

_POSH_RELAY_
	Remote *host:session* bootstrap selection (default on): the
	single-model frame relay, in which *posh-server* forwards the session
	daemon's frames directly instead of running an inner *posh attach* in a
	second terminal (RFC 0008). _0_, _false_, _off_ or _no_ (trimmed,
	case-insensitive) forces the legacy inner-attach bootstrap. A relay bootstrap also auto-falls-back to the legacy path
	against a daemon that does not emit frames, so both interoperate with
	no flag day.

_POSH_NO_TERM_INIT_
	Set by *--no-init*; suppresses the alternate-screen takeover.

_POSH_FORWARD_AGENT_
	Agent-forwarding default for roaming connections (FDR 0004),
	overridden by *-A*/*-a*. *no* or *0* disables forwarding; any other
	value is a socket path to forward instead of _$SSH_AUTH_SOCK_. Unset
	means the best-effort default (forward _$SSH_AUTH_SOCK_ when set).

_POSH_CHANNELS_
	Opt in to the RFC 0011 channel-envelope protocol for roaming
	connections (*1*, *true*, *on*, or *yes*): the ssh bootstrap then
	invokes the remote server with *--channels*, and the session stream
	and forwarded agent connections ride multiplexed channels on one
	sealed datagram flow. Default off; the baseline wire is unchanged
	without it. The per-destination mux endpoint (_POSH_MUX_, default
	on) always speaks the enveloped protocol on its own agent-only
	connection regardless of this variable, which governs only the
	session connections.

_POSH_MUX_
	The per-destination mux endpoint for agent forwarding, default ON
	(FDR 0014): one local daemon per destination owns a single
	agent-only RFC 0011 connection (bootstrapping *posh-server agent*
	on the remote), and sessions connect with their own forwarding off.
	With every local invocation for a destination on the default, the
	remote _agent/sock_ has exactly one owner per client host by
	construction instead of an election among connections; with mixed
	usage — some invocations opted out — the mux endpoint instead
	participates in the _agent/sock_ election as a full sibling of the
	remaining per-connection endpoints (see *posh-server*(1)).
	_POSH_MUX=0_ (or *false*, *off*, *no*) opts out: every connection
	then forwards independently through the per-connection election,
	exactly the pre-promotion behaviour. If the endpoint cannot be
	reached or spawned (an older remote *posh-server* without the
	*agent* verb included), the invocation warns once and falls back to
	per-connection forwarding. TCP port forwarding (*-L*) has no such
	fallback: it rides the endpoint only.

	One endpoint serves one machine, however it is spelled (posh#293).
	Before the endpoint is keyed, *ssh -G* gives the effective user, host
	name and port, and the system resolver gives the host name's canonical
	(fully qualified) name — no addresses are compared. The key is the user,
	the fully qualified name and the port, plus a short digest of the ssh
	settings that change where or how the connection goes: *ProxyJump*,
	*ProxyCommand*, *IdentityFile*, *IdentityAgent*, *IdentitiesOnly*,
	*CertificateFile* and *HostKeyAlias*. So _box_ and _box.example.net_
	share one endpoint, while another user, another port, or two ssh
	aliases of one machine with different proxy or identity settings get
	their own. Doubt splits: if *ssh -G* or the resolver gives no answer
	within one second (or *ssh* is not on PATH), the key is made from the
	name as typed, exactly as before, and a wrong split only costs a second
	connection. An endpoint started under an older key keeps serving its
	windows; it is simply not found by the new spelling. *mux ls* shows each
	endpoint's canonical name (_name=_) and the spellings that led to it
	(_spellings=_). The lookups add about 25 ms to an open on a networked
	host (measured with *just debug-endpoint-name-time*), once per
	invocation.

	While the endpoint owns forwarding, the session bootstrap still hands
	the new session _SSH_AUTH_SOCK=<base>/agent/sock_ (the stable path the
	endpoint claims, valid across endpoint respawns and wire reconnects)
	— carried to the remote as the _POSH_AGENT_EXPORT=1_ prefix on the
	bootstrap command, which an older *posh-server* ignores — and the
	bootstrap *ssh* itself runs with *-a*: an OpenSSH-forwarded agent
	socket in the session's environment would be a connection-bound
	competitor that dies with the bootstrap's TCP connection, the very
	dependency posh removes. An explicit *-A* after *start --ephemeral*
	still forwards the real agent on that bootstrap. A remote *posh-server* that has the
	*agent* verb but predates the export acknowledges nothing, and the
	client then warns once that the session has no forwarded agent until
	the remote is upgraded (_POSH_MUX=0_ restores per-connection
	forwarding meanwhile) — the one mixed-version shape this makes
	worse than before, surfaced rather than silent.

_POSH_MUX_SESSIONS_
	M2 session sharing, default ON (promoted 2026-09-03): a
	named-session attach (_host:session_) rides the mux endpoint's
	one connection as a session channel — no per-invocation ssh
	bootstrap, attach latency drops to a unix-socket hop, and the
	palette's *About / transport info* shows the mode. Set to *0*
	(or *false*, *off*, *no*) to opt out and restore the
	per-invocation attach; requires _POSH_MUX_ on and agent forwarding
	resolved on. Any failure (endpoint unreachable, channel refused,
	an older remote) falls back to a per-invocation connection with a
	one-line warning. Once riding the mux, a session SURVIVES a wire
	outage: when the endpoint's wire is judged dead and reconnects,
	the daemon retains the channel and reattaches it to the surviving
	remote session — the screen stalls with the *Last contact N ago*
	banner and resumes when the wire returns, the same roaming
	behaviour as a per-invocation connection. Ephemeral shells
	(*start --ephemeral*) never ride the mux.

_POSH_CONGESTION_
	The RFC 0011 sender-side congestion response for agent channels,
	default ON: consecutive unacknowledged retransmissions back off
	exponentially (up to 8× the retransmission timeout), and a
	per-connection AIMD budget bounds the aggregate agent data offered
	per timeout window on congested paths. Uncongested connections are
	unaffected (the budget only engages after a loss signal).
	_POSH_CONGESTION=0_ (or *false*, *off*, *no*) restores the
	fixed-rate re-offer behaviour — a rollback switch, not a tuning
	knob; fresh data and acknowledgements are never delayed either way.

_POSH_CLIENT_ID_
	Override the client-host identity the mux endpoint reports to the
	remote (default: the local hostname). Each endpoint appends a dot and
	a short hash of its socket directory, destination and protocol
	version, so the remote socket is _agent/mux-<id>.<hash>.sock_: two
	endpoints on one client host (another build, another _POSH_DIR_,
	*-4*) never share a remote name, and one endpoint keeps its name
	across reconnects (posh#211). The id is what the FDR 0014 election
	ranks; set it when two client machines share a hostname. Sanitized
	before use: letters, digits, dot, underscore, and dash pass through;
	any other byte becomes a dash.

_POSH_MUX_PERSIST_
	Seconds the mux endpoint's connection lingers after the last local
	invocation for its destination exits (default *3600*, one hour, since
	posh#291; it was *60*; *0* = exit immediately when the last
	invocation ends, with no linger at all). The connection keeps one key
	for its whole life until rekey (posh#145) exists; set a shorter value
	to keep less.
	Seconds, like the other timeout knobs
	(_POSH_SERVER_NETWORK_TMOUT_). Agent service is off while
	lingering — the linger keeps only the connection warm for the next
	invocation. The value governs only that post-invocation window: a
	freshly spawned endpoint always waits a short spawn grace for its
	first invocation to register, even at *0*. While an *agent keep*
	lasts there is no linger; it starts when the keep ends.

_POSH_MUX_CONNECT_TMOUT_
	Seconds the mux endpoint's bootstrap ssh may take to connect, passed
	as its _ConnectTimeout_ (default *60*; *0* passes none, so ssh's own
	limit applies). It covers the TCP connect and ssh's banner exchange,
	which on a very lossy link can take longer than the old 10 s bound.
	When a foreground attach's endpoint bootstrap fails on this timeout,
	posh does not start a second, per-invocation ssh (it would repeat the
	same slow handshake from zero); it reports the timeout and this
	variable. Other bootstrap failures still fall back. The cost of a
	longer bound: a host that never answers holds every invocation to it
	for that long, since the endpoint is shared. posh#290.

_POSH_SSH_SHARE_
	Share one ssh login between the control ssh connections of one
	front-door use, default ON. The interactive remote *posh list*
	behind *ph host:* (and a typed *posh list host:*) runs with
	_-o ControlMaster=auto_, _ControlPath=<base>/ssh/%C_,
	_ControlPersist=60_ and a keepalive (_ServerAliveInterval=15_,
	_ServerAliveCountMax=2_), and the cold mux-endpoint bootstrap that
	follows the picker's choice rides that same connection — a cold
	*ph host:* then pays one fresh ssh login instead of two, and another
	*ph host:* within a minute pays none. The master lingers 60 seconds
	after its last use and dies within about 30 seconds if its TCP
	connection is lost. A non-interactive list (completion, scripts)
	never starts one, and a detached endpoint's reconnect never rides
	one. These options override any _ControlMaster_/_ControlPath_ in your
	ssh config for those two connections. _POSH_SSH_SHARE=0_ (or
	*false*, *off*, *no*) restores one fresh ssh login per connection
	and leaves connection sharing to your ssh config.

_POSH_CONNECT_TMOUT_
	Seconds to wait for the first frame of a connection (default *15*;
	*0* waits forever). On a mux session channel, a timeout falls back
	to a per-invocation connection — a second ssh bootstrap — so raise
	it on a link that is slow but alive. See *posh-client*(1).

_POSH_AGENT_NOTICE_
	When agent forwarding is active, a rate-limited banner (at most one
	per minute) reports when the remote host opens a connection to your
	forwarded agent — the ambient signal that it is being used. Enabled
	by default; set to *no*, *0*, *false* or *off* (trimmed,
	case-insensitive) to silence it.

_POSH_SERVER_NETWORK_TMOUT_
	Server exits after N seconds without client contact (0 = never,
	the default). See *posh-server*(1).

_POSH_SERVER_SIGNAL_TMOUT_
	On SIGUSR1, the server exits if the client has been silent for N
	seconds (0 = never, the default). See *posh-server*(1).

_POSH_DEBUG_LOG_
	Path to a diagnostics log for the roaming remote transport. Opt-in:
	when set to a writable path, *posh client* and *posh server* each
	append periodic one-line summaries (RTT, bandwidth, frame counts,
	full-vs-diff economics, prediction state, render activity, per-frame
	compute timing) plus _#wedge_ breadcrumbs, rotated at 5 MB. For the
	bare _host:session_ form the path is forwarded to the remote, so the
	server logs there (failing closed if not writable). The on-demand
	*SIGUSR2* dump (*SIGNALS*) shares this sink. Unset disables logging.
	See *posh-client*(1) and *posh-server*(1).

# SIGNALS

The roaming transport responds to two diagnostic signals, sent to the
*posh server* or *posh client* process (find server pids with *posh
list* on the host, or _ps_):

*SIGUSR1*
	Asks an idle server to wind down, gated by
	_$POSH_SERVER_SIGNAL_TMOUT_. See *posh-server*(1).

*SIGUSR2*
	Dumps a one-line snapshot of live transport state — peer address,
	last-heard and last-send ages, acked-vs-current frame, RTT — to the
	_$POSH_DEBUG_LOG_ sink or a per-pid default file. The on-demand way
	to introspect a wedged, already-running server or client without
	restarting it. See *posh-server*(1) and *posh-client*(1).

# EXAMPLES

Attach to (or create) a local session:

```
posh dev
```

Start a session on a remote host and pick it up later from another
machine — it keeps running across the detach and the network change:

```
laptop$ posh box:dev
laptop$ <Ctrl-\>            # detach
desktop$ posh box:dev      # same session, full replay
```

An explicit throwaway roaming shell on a host (no persistence; the bare
*posh box* form errors with the host's session list instead):

```
posh start --ephemeral box
posh start --ephemeral user@box -- htop
```

List local and remote sessions:

```
posh list
posh list box:
```

Keep a development server on the host's loopback reachable from this
machine's browser while roaming, with no terminal (the equivalent of
*ssh -N -L 5173:127.0.0.1:5173 -L 8790:127.0.0.1:8790 user@box*):

```
posh -N -L 5173:127.0.0.1:5173 -L 8790:127.0.0.1:8790 user@box
```

The same forward for as long as a session's viewport is open:

```
posh -L 5173:127.0.0.1:5173 box:dev
```

# SEE ALSO

*posh-server*(1), *posh-client*(1), *posh*(7), *ssh*(1), *mosh*(1)

# COPYING

posh is free software, licensed under the GNU General Public License
version 3 or later. It is a combined Rust rewrite of zmx (local session
persistence) and mosh (roaming remote terminal).
