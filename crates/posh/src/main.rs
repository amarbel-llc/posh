//! posh: persistent, roaming terminal sessions.
//!
//! Combines zmx-style local session persistence (daemon-per-session over
//! Unix sockets) with mosh-style roaming remote sessions (encrypted UDP).

mod completions;
mod overlay;
mod picker;
mod pty;
mod remote;
mod session;
mod tailnet;
mod target;
mod terminfo;
mod util;
mod viewport_status;

use posh_proto::caps::SessionKind;
use remote::datagram::Family;
use session::{Config, ListFormat};
use util::{Error, Result};

// The build IDENTITY, `<version>+<sha>`, composed once in posh_build from
// version.env (POSH_VERSION) plus the git rev (POSH_GIT_SHA); see
// eng-versioning(7). What `posh version` prints and what every build surface
// renders: a version alone does not identify a build — one host routinely runs
// several daemons all reporting the same POSH_VERSION. The two parts stay
// separate on the wire (`caps::ServerIdent`), which joins them with `build()`.
const BUILD: &str = env!("POSH_BUILD");

fn main() {
    let result = run();
    // The viewport status socket (RFC 0014 §6) lives in a static: unbind on
    // every way out so its files never outlive the process.
    viewport_status::shutdown();
    // FDR 0023: what the endpoint said about this session's `-L` forwards
    // while the viewport owned the terminal.
    report_session_forward_notices();
    if let Err(e) = result {
        eprintln!("posh: {e}");
        std::process::exit(1);
    }
}

/// One invocation, then the FDR 0016 re-attach loop: an attach that ended
/// with a picker selection (`session.switch`, recorded by the client through
/// `picker::request_switch`) or a *Back* (`session.pop`) is followed by an
/// attach to that target — via the same routing as typing it to `ph` — until
/// an attach ends without one. The session stack (stacked switching): a
/// switch pushes the session it leaves, unconditionally; a *Back* pops its
/// target. A transition never kills — that is deferred to v2 session
/// management, and popping back is the cleanup in the meantime.
/// An attach that ends because its session ENDED or was LOST — not a quit or
/// detach the user asked for — pops on its own (`picker::auto_pop`): the
/// viewport returns to the session under it, with a banner saying why. With
/// nothing to pop, the ended session's exit status becomes the process's,
/// and a lost one is reported on stderr. The viewport status socket (RFC
/// 0014 §6), bound by the first attach, is refreshed at every stack /
/// current change here; the overlay helpers refresh it themselves.
fn run() -> Result<()> {
    let once = run_once();
    viewport_status::refresh_now();
    once?;
    let mut effects: std::collections::VecDeque<picker::Effect> =
        picker::dispatch(picker::Event::AttachReturned).into();
    while let Some(effect) = effects.pop_front() {
        match effect {
            picker::Effect::Dial { target } => {
                viewport_status::refresh_now();
                let dispatched = dispatch_ph(ph_parse(Some(&target)), &picker::default_group());
                viewport_status::refresh_now();
                match dispatched {
                    // The attach ran and returned; its client noted why.
                    Ok(()) => effects.extend(picker::dispatch(picker::Event::AttachReturned)),
                    Err(e) => {
                        // The target is gone. An automatic pop keeps popping
                        // past it (the cascade); an explicit transition that
                        // went nowhere is just an error, and the reducer
                        // says which by whether it hands back anything.
                        let next = picker::dispatch(picker::Event::DialFailed { target });
                        if next.is_empty() {
                            report_pop_notice();
                            return Err(e);
                        }
                        effects.extend(next);
                    }
                }
            }
            picker::Effect::RefreshStatus => viewport_status::refresh_now(),
            picker::Effect::Exit { end, skipped } => {
                if !skipped.is_empty() {
                    let names = skipped
                        .iter()
                        .map(|e| picker::display_target(&e.target))
                        .collect::<Vec<_>>()
                        .join(", ");
                    eprintln!("posh: also gone: {names}");
                }
                // Unbind before the `process::exit` inside, which skips
                // `main`'s.
                viewport_status::shutdown();
                return exit_with_attach_end(end);
            }
        }
    }
    // The reducer asked for nothing: the viewport has nowhere left to be.
    viewport_status::shutdown();
    Ok(())
}

/// An automatic pop whose re-dial failed: say what happened to the session
/// that ended before the caller says why the fallback failed.
fn report_pop_notice() {
    if let Some(n) = picker::take_pending_notice() {
        eprintln!("posh: {}", n.banner());
    }
}

/// The front door's last word on an attach nothing followed: a session that
/// ended hands its shell's exit status out as our own (github #18); one the
/// daemon reported as killed / signaled / failed (posh#194), or one that was
/// lost, is named on stderr first (nothing else says so once the tty is
/// restored). A shell's own exit and a quit are silent.
fn exit_with_attach_end(end: Option<picker::AttachEnd>) -> Result<()> {
    use posh_proto::caps::SessionEnd;
    let Some(end) = end else { return Ok(()) };
    let explained = match &end {
        picker::AttachEnd::Ended { cause, .. } => {
            !matches!(cause, None | Some(SessionEnd::Exited))
        }
        picker::AttachEnd::Lost(_) => true,
        picker::AttachEnd::Quit => false,
    };
    if explained {
        if let Some(label) = end.label() {
            let left = picker::current().unwrap_or_else(|| "session".to_string());
            eprintln!("posh: session {left} {label}");
        }
    }
    match end {
        picker::AttachEnd::Ended { code, .. } if code != 0 => {
            // This exit skips `main`'s tail (FDR 0023 forward notices).
            report_session_forward_notices();
            std::process::exit(code)
        }
        _ => Ok(()),
    }
}

/// Whether argv[0]'s basename is `name` (the `bin/posh-server` / `bin/ph`
/// symlinks route on it).
fn invoked_as(name: &str) -> bool {
    std::env::args()
        .next()
        .as_deref()
        .map(std::path::Path::new)
        .and_then(|p| p.file_name())
        .is_some_and(|n| n == name)
}

fn run_once() -> Result<()> {
    let argv: Vec<String> = std::env::args().skip(1).collect();

    // mosh-server parity: the package installs `bin/posh-server -> posh`;
    // invoked under that name every argument belongs to the server
    // subcommand (`posh-server new -p ...` == `posh server new -p ...`),
    // which is what the ssh bootstrap runs on the remote host.
    if invoked_as("posh-server") {
        return cmd_server(&argv);
    }

    // FDR 0015: the package also installs `bin/ph -> posh`; invoked as `ph`, the
    // front-door router owns the whole argv (its own `-g` plus the terse
    // colon-discriminator grammar), so it returns before posh's global flag loop.
    if invoked_as("ph") {
        return cmd_ph(&argv);
    }

    let mut group = std::env::var("POSH_GROUP").unwrap_or_else(|_| "default".to_string());
    // SSH agent forwarding (FDR 0004): the client-side flag, highest precedence
    // in `resolve_forward_policy`. Only the roaming `host:session` path acts on
    // it; `posh ssh` passes a literal `-A` through to real ssh instead.
    let mut forward_flag = remote::agent::ForwardFlag::Unset;
    // Local TCP port forwarding (FDR 0023), OpenSSH's spelling: `-L` values
    // accumulate, `-N` asks for the forwards alone, with no session.
    let mut forwards: Vec<remote::forward::ForwardSpec> = Vec::new();
    let mut forward_only = false;

    let mut i = 0;
    while i < argv.len() {
        match argv[i].as_str() {
            "-L" => {
                let value = argv.get(i + 1).ok_or_else(|| {
                    Error::from("-L requires [bind_address:]port:host:hostport")
                })?;
                forwards.push(remote::forward::ForwardSpec::parse(value)?);
                i += 2;
            }
            // ssh's attached form, `-L5173:127.0.0.1:5173`.
            arg if arg.starts_with("-L") && arg.len() > 2 => {
                forwards.push(remote::forward::ForwardSpec::parse(&arg[2..])?);
                i += 1;
            }
            "-N" => {
                forward_only = true;
                i += 1;
            }
            "-g" | "--group" => {
                group = argv
                    .get(i + 1)
                    .ok_or_else(|| Error::from("--group requires a value"))?
                    .clone();
                i += 2;
            }
            "-a" | "--no-forward-agent" => {
                forward_flag = remote::agent::ForwardFlag::Disable;
                i += 1;
            }
            "-A" | "--forward-agent" => {
                forward_flag = remote::agent::ForwardFlag::ExplicitOn;
                i += 1;
            }
            // Long-option-with-`=` only, so bare `-A host` never swallows the
            // target word (FDR 0004 Interface).
            arg if arg.starts_with("--forward-agent=") => {
                let path = arg.strip_prefix("--forward-agent=").unwrap();
                forward_flag = remote::agent::ForwardFlag::Path(path.into());
                i += 1;
            }
            "--no-init" => {
                // mosh --no-init parity: travels as an environment variable
                // (like MOSH_NO_TERM_INIT) so it reaches the attach/remote
                // client wherever the grammar dispatch lands.
                std::env::set_var("POSH_NO_TERM_INIT", "1");
                i += 1;
            }
            "--record" => {
                // Tee the session's PTY output into a .castx recording. Travels
                // as an env var (like --no-init) so it survives the daemon's
                // double-fork; daemon_main opens it. poshterity(1) replays it.
                let file = argv
                    .get(i + 1)
                    .ok_or_else(|| Error::from("--record requires a value"))?
                    .clone();
                std::env::set_var("POSH_RECORD_FILE", &file);
                i += 2;
            }
            _ => break,
        }
    }
    let rest = &argv[i..];

    if forward_only {
        return cmd_forward_only(rest, &forwards, &forward_flag);
    }
    if !forwards.is_empty() {
        // Forwards ride a remote session's invocation; anything else has no
        // connection to carry them.
        let remote_session = rest.first().is_some_and(|t| {
            matches!(target::Target::parse(t), target::Target::RemoteSession { .. })
        });
        if !remote_session {
            return Err(Error::from(
                "-L forwards ride a remote session (posh -L ... host:session) \
                 or run alone (posh -N -L ... host)",
            ));
        }
    }

    let Some(command) = rest.first() else {
        return session::cmd_list(&Config::new(&group)?, ListFormat::Default, false);
    };
    let args = &rest[1..];

    match command.as_str() {
        "help" | "h" | "-h" | "--help" => {
            print!("{HELP}");
            Ok(())
        }
        "version" | "v" | "-V" | "--version" => {
            println!("posh {BUILD}");
            Ok(())
        }
        "list" | "ls" | "l" => {
            let (format, watch, interval) = parse_list_args(args)?;
            // posh#215: the terminal table hides system sessions unless asked.
            let include_system = args.iter().any(|a| a == "--include-system-sessions");
            // `posh list box:` — remote listing through the namespace
            // (RFC 0001 §1): a trailing-colon host queries the host over
            // ssh and renders through the SAME mesa table as the local
            // listing (names prefixed so rows paste back in); --short and
            // --json keep their machine shapes. The local `-g`/$POSH_GROUP
            // scopes the remote probe (#66), so a session in a non-default
            // group on the remote is visible.
            if let Some(arg) = args.iter().find(|a| !a.starts_with('-')) {
                if arg.ends_with(':') {
                    if let target::Target::Host { user, host } = target::Target::parse(arg) {
                        if watch {
                            return Err(Error::from(
                                "--watch is local-only (drop the host: target)",
                            ));
                        }
                        return cmd_list_remote(user, host, &group, format, include_system);
                    }
                }
            }
            if watch {
                return cmd_list_watch(&group, interval, include_system);
            }
            // Sessions only: the mux endpoints have their own table
            // (`posh mux ls`).
            session::cmd_list(&Config::new(&group)?, format, include_system)
        }
        // `posh status [session]` (RFC 0014 §4.3): the session's status
        // socket — daemon build, gates, and every attached client's echo
        // model / control / srtt / build. With no argument it reads the
        // ENCLOSING session via $POSH_SESSION/$POSH_GROUP, the in-session
        // "what echo mode am I being viewed through" answer.
        "status" | "st" => {
            // `--viewport [pid]` (RFC 0014 §6): a front-door process's own
            // session stack and live overlays, or the live viewport pids.
            if args.iter().any(|a| a == "--viewport") {
                let pid = match args.iter().find(|a| !a.starts_with('-')) {
                    Some(p) => Some(p.parse::<u32>().map_err(|_| {
                        Error::Msg(format!("status --viewport: {p} is not a pid"))
                    })?),
                    None => None,
                };
                return viewport_status::cmd_status(pid);
            }
            let name = args.iter().find(|a| !a.starts_with('-')).map(String::as_str);
            let group = match name {
                Some(_) => group,
                None => std::env::var("POSH_GROUP").unwrap_or(group),
            };
            session::cmd_status(&Config::new(&group)?, name)
        }
        "attach" | "a" => cmd_attach(&group, args, &forward_flag),
        "start" | "s" => cmd_start(&group, args, &forward_flag),
        "kill" | "k" => {
            // `--unless-attached` (FDR 0016): keep a session other viewports
            // are attached to — the switcher's non-forced cleanup.
            let unless_attached = args.iter().any(|a| a == "--unless-attached");
            let names: Vec<&str> =
                args.iter().filter(|a| !a.starts_with("--")).map(String::as_str).collect();
            if names.is_empty() {
                return Err(Error::from("kill requires a session name"));
            }
            session::cmd_kill(&Config::new(&group)?, &names, unless_attached)
        }
        "detach" | "d" => {
            session::cmd_detach(&Config::new(&group)?, args.first().map(|s| s.as_str()))
        }
        "detach-all" | "da" => session::cmd_detach_all(&Config::new(&group)?),
        // PROTOTYPE app-presented modal (session/modal.rs): exit 0 = proceed
        // (timeout / restart now / no viewer), 10 = cancelled, 11 busy, 12 invalid.
        "modal" => {
            let code = session::cmd_modal(&group, args)?;
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
        "run" | "r" => {
            let name = args
                .first()
                .ok_or_else(|| Error::from("run requires a session name"))?;
            let mut cmd_args = &args[1..];
            if cmd_args.first().map(|s| s.as_str()) == Some("--") {
                cmd_args = &cmd_args[1..];
            }
            session::cmd_run(&Config::new(&group)?, name, cmd_args)
        }
        // FDR 0020: retired — name the replacement rather than fall through
        // to an unknown-command error, so muscle memory gets an answer.
        "fork" | "f" => Err(Error::from(
            "fork was removed; use 'posh start -- <cmd>' inside the session (FDR 0020)",
        )),
        "groups" | "gs" => session::cmd_groups(),
        // Tailnet peer names (MagicDNS), one per line — the completion source
        // for tab-completing tailscale hosts; empty/silent without tailscale.
        "tailnet" => {
            for name in tailnet::names() {
                println!("{name}");
            }
            Ok(())
        }
        "history" | "hi" => cmd_history(&group, args),
        "completions" | "c" => {
            let shell_arg = args
                .first()
                .ok_or_else(|| Error::from("usage: posh completions <bash|zsh|fish> [ph]"))?;
            let shell = completions::Shell::from_str(shell_arg)
                .ok_or_else(|| Error::Msg(format!("unknown shell {shell_arg} (bash, zsh, or fish)")))?;
            // `posh completions <shell> ph` emits the ph front-door completion
            // (FDR 0015); without the `ph` arg it emits posh's own.
            if args.get(1).map(String::as_str) == Some("ph") {
                let script = completions::ph_script(shell).ok_or_else(|| {
                    Error::from("ph completions are available for fish and bash (zsh is a follow-up)")
                })?;
                println!("{script}");
            } else {
                println!("{}", shell.script());
            }
            Ok(())
        }
        "server" => cmd_server(args),
        "client" => cmd_client(args),
        "mux" => cmd_mux(args),
        "agent" => cmd_agent(args),
        // FDR 0011/0015: the explicit ephemeral-shell wrapper is retired with
        // the bare-host form; cmd_ssh survives internally behind the explicit
        // `start --ephemeral` opt-out.
        "ssh" => Err(Error::from(
            "posh ssh is retired (FDR 0011): durable sessions are the default.\n  \
             attach or create: posh <host>:<session>  (or `ph <host>:<session>`)\n  \
             throwaway roaming shell (old behavior, same flags): \
             posh start --ephemeral [user@]host [-4|-6] [-p PORT[:PORT2]] [-- command...]",
        )),
        // `posh rec ...` == the standalone `poshterity` binary: deterministic
        // recording replay (poshterity owns the logic; this is just an alias).
        "rec" => poshterity::cli::run(args).map_err(Error::from),
        name if !name.starts_with('-') => match target::Target::parse(name) {
            // Bare `posh <name>` attaches an existing local session (strict,
            // FDR 0015 Phase B); `posh start` / `ph` create.
            target::Target::LocalSession { .. } => cmd_attach(&group, rest, &forward_flag),
            // `posh :grp/dev` — explicit local, with optional group.
            target::Target::Local { group: g, session } => {
                let mut args = vec![session];
                args.extend_from_slice(&rest[1..]);
                cmd_attach(&g.unwrap_or(group), &args, &forward_flag)
            }
            // FDR 0011: a bare host no longer spawns an ephemeral roaming
            // shell — durable sessions are the default. `posh` errors with
            // the candidate list (the non-TTY discipline); the host-scoped
            // picker is `ph host:` (FDR 0016); `start --ephemeral` is the
            // opt-out.
            target::Target::Host { user, host } => {
                Err(bare_host_guidance(user, host, &group))
            }
            // `posh host:grp/dev` — persistent remote session over the
            // roaming transport (RFC 0001 §2).
            target::Target::RemoteSession {
                user,
                host,
                group: g,
                session,
            } => {
                if !forwards.is_empty() {
                    // Set up BEFORE the terminal takeover, so a port that is
                    // taken (or a server too old) is a plain error on the
                    // primary screen and nothing attaches.
                    if parse_remote_session_extra(&rest[1..]).0 {
                        return Err(Error::from(
                            "-L cannot be combined with --detach: a forward lives \
                             with its invocation (use posh -N -L ... host)",
                        ));
                    }
                    let dest = ph_dest(user.as_deref(), &host);
                    hold_session_forwards(setup_forwards(&dest, &forwards, &forward_flag)?);
                }
                cmd_ssh_session(user, host, g, &group, session, &rest[1..], &forward_flag)
            }
        },
        flag => Err(Error::Msg(format!("unknown option {flag} (see posh help)"))),
    }
}

/// Registers `specs` with the mux endpoint for `dest` (FDR 0023) and says
/// what is being forwarded. All or nothing: an address that cannot be bound,
/// a far end that does not serve forwarding, or no endpoint at all is an
/// error that names the cause and states that no forward exists. A cold
/// endpoint's bootstrap ssh runs here, in the foreground, so its prompts are
/// answered.
fn setup_forwards(
    dest: &str,
    specs: &[remote::forward::ForwardSpec],
    forward_flag: &remote::agent::ForwardFlag,
) -> Result<remote::mux::ForwardHandle> {
    let asked: Vec<String> = specs.iter().map(|s| s.bind_port.to_string()).collect();
    let none_set_up = |e: Error| {
        Error::Msg(format!(
            "{e}\nposh: no forwards were set up (asked for {})",
            asked.join(", ")
        ))
    };
    if !remote::mux::mux_selected() {
        return Err(none_set_up(Error::from(
            "port forwarding rides the mux endpoint, which POSH_MUX=0 turns off",
        )));
    }
    let seed = remote::mux::seed_cold_endpoint_foreground(dest, Family::Auto, None)
        .map_err(none_set_up)?;
    let handle = remote::mux::ensure_forwards(
        remote::mux::EndpointRequest {
            dest: dest.to_string(),
            family: Family::Auto,
            port_range: None,
            // A daemon this spawns is an ordinary endpoint, so a session
            // that joins it later still gets agent forwarding. The forward
            // itself never turns agent service on (a hold, not a ref).
            agent_source: resolve_agent_source(forward_flag),
            seed,
        },
        specs,
    )
    .map_err(none_set_up)?;
    for spec in specs {
        eprintln!(
            "posh: forwarding {} -> {} on {dest}",
            spec.bind_label(),
            spec.target_label()
        );
    }
    Ok(handle)
}

/// `posh -N -L ... [user@]host` (FDR 0023): the forwards alone. Stays in the
/// foreground until interrupted; the forwards end with it. No session ref is
/// taken, so the endpoint's agent service stays off for as long as this is
/// the only thing holding it.
fn cmd_forward_only(
    rest: &[String],
    specs: &[remote::forward::ForwardSpec],
    forward_flag: &remote::agent::ForwardFlag,
) -> Result<()> {
    const USAGE: &str =
        "usage: posh -N -L [bind_address:]port:host:hostport [-L ...] [user@]host";
    if specs.is_empty() {
        return Err(Error::Msg(format!("-N needs at least one -L forward\n{USAGE}")));
    }
    let [target] = rest else {
        return Err(Error::from(USAGE));
    };
    let dest = match target::Target::parse(target) {
        target::Target::Host { user, host } => ph_dest(user.as_deref(), &host),
        // Under -N a bare word is a host, as it is to ssh.
        target::Target::LocalSession { name } => name,
        target::Target::RemoteSession { .. } | target::Target::Local { .. } => {
            return Err(Error::Msg(format!(
                "-N takes a host, not a session; drop -N to forward for the life \
                 of a session's viewport\n{USAGE}"
            )))
        }
    };
    util::install_daemon_signal_handlers();
    let mut handle = setup_forwards(&dest, specs, forward_flag)?;
    loop {
        if util::take_flag(&util::SIGTERM_RECEIVED) {
            return Ok(());
        }
        match handle.next_event(std::time::Duration::from_millis(500)) {
            None => {}
            Some(remote::mux::ForwardEvent::Notice { fatal, text }) => {
                if fatal {
                    return Err(Error::Msg(format!("{text}; the forwards are closed")));
                }
                eprintln!("posh: {text}");
            }
            Some(remote::mux::ForwardEvent::EndpointGone) => {
                return Err(Error::from(
                    "the mux endpoint went away, and the forwards with it; run the command again",
                ))
            }
        }
    }
}

/// What the endpoint said about a session invocation's forwards while the
/// viewport owned the terminal; printed by [`report_session_forward_notices`]
/// once the terminal is restored.
static SESSION_FORWARD_NOTICES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Keeps a session invocation's forwards for the life of the PROCESS — across
/// the FDR 0016 re-attach loop, not just the first attach — by parking the
/// handle on a thread that also drains the endpoint's notices (an unread
/// socket would eventually cost the forwards).
fn hold_session_forwards(mut handle: remote::mux::ForwardHandle) {
    std::thread::spawn(move || loop {
        match handle.next_event(std::time::Duration::from_secs(1)) {
            None => {}
            Some(remote::mux::ForwardEvent::Notice { text, .. }) => {
                if let Ok(mut held) = SESSION_FORWARD_NOTICES.lock() {
                    // Bounded: a flapping target must not grow this forever.
                    if held.len() < 64 {
                        held.push(text);
                    }
                }
            }
            Some(remote::mux::ForwardEvent::EndpointGone) => {
                if let Ok(mut held) = SESSION_FORWARD_NOTICES.lock() {
                    held.push("the mux endpoint went away, and the forwards with it".to_string());
                }
                return;
            }
        }
    });
}

fn report_session_forward_notices() {
    if let Ok(mut held) = SESSION_FORWARD_NOTICES.lock() {
        for text in held.drain(..) {
            eprintln!("posh: {text}");
        }
    }
}

/// `posh attach`: strict attach to an existing session, `--create` /
/// `--detach` for the create-or-attach / create-or-ensure forms, local or
/// (for a `host:session` target) remote. A `--kind` is honored by the local
/// creates only: on the remote branch it is parsed and then DISCARDED — the
/// remote inner argv does not carry it yet, so a remote create stays that
/// remote's default (named). Intentional for now.
fn cmd_attach(
    group: &str,
    args: &[String],
    forward_flag: &remote::agent::ForwardFlag,
) -> Result<()> {
    let AttachArgs { detach: detach_flag, create: create_flag, kind, name, command } =
        parse_attach_args(args)?;
    let command = (!command.is_empty()).then(|| command.to_vec());
    // A `--kind` on attach names the kind a create-or-attach / ensure would
    // create with; absent, an attach-created session is named (its name was
    // chosen by the caller). The remote branch below does not carry it yet.
    let kind = kind.unwrap_or(SessionKind::Named);
    // Remote strict attach (posh#176): a `host:session`-shaped target rides
    // the roaming path, with the strict contract enforced by a probe. ONLY
    // the full RemoteSession form classifies — a bare word that merely
    // parses as a host (`my.project`) stays a literal local name, preserving
    // (most of) RFC 0001's explicit-attach escape hatch; see
    // `attach_remote_target`.
    if let Some((user, host, g, session)) = attach_remote_target(name) {
        // `--create` is the explicit create-or-attach; `--detach` is the
        // create-or-ensure spawn. Both skip the strictness probe and use the
        // native create-or-attach path directly. A plain attach probes first
        // and errors if the session is absent (the FDR 0011 strict contract;
        // same non-atomicity caveat as `posh start` — a session killed
        // between probe and attach surfaces as the create path recreating
        // it, never a hard error).
        if !create_flag && !detach_flag {
            let probe_group = g.as_deref().unwrap_or(group);
            let names = remote_session_names(user.as_deref(), &host, probe_group)?;
            if !names.iter().any(|n| n == &session) {
                let dest = ph_dest(user.as_deref(), &host);
                return Err(Error::Msg(format!(
                    "posh attach: no session {session} on {dest} \
                     (use `posh start {dest}:{session}` to create, or `ph`)"
                )));
            }
        }
        let command_slice = command.unwrap_or_default();
        return cmd_ssh_session(
            user,
            host,
            g,
            group,
            session,
            &start_remote_extra(detach_flag, &command_slice),
            forward_flag,
        );
    }
    // posh#165: a detached remote spawn asks for the stable agent path the
    // way the roaming bootstrap does (`cmd_server`). Read and scrubbed here;
    // a session CREATED below inherits SSH_AUTH_SOCK from this process at
    // the daemon's fork, exactly as the relay seeds it.
    let agent_export = remote::sshwrap::agent_export_requested();
    std::env::remove_var(remote::sshwrap::AGENT_EXPORT_ENV);
    if let Some((var, value)) = remote::agent::session_auth_env(None, agent_export) {
        std::env::set_var(var, value);
    }
    session::client::cmd_attach(
        &Config::new(group)?,
        name,
        command,
        detach_flag,
        create_flag,
        kind,
    )
}

/// Classify a `posh attach` target as remote: ONLY the full
/// `[user@]host:[group/]session` form. Everything else — including tokens
/// that parse as a bare Host (`my.project`, `user@box`) or an explicit local
/// (`:dev`) — is returned as `None` and treated as a LITERAL local session
/// name, exactly as before. This keeps RFC 0001's explicit-attach escape
/// hatch for `/`- and `.`-containing names; the one narrowing (amended in
/// RFC 0001 §1, 2026-09-03) is that a local name containing a `:` that
/// completes the host:session shape is no longer addressable here.
fn attach_remote_target(name: &str) -> Option<(Option<String>, String, Option<String>, String)> {
    match target::Target::parse(name) {
        target::Target::RemoteSession { user, host, group, session } => {
            Some((user, host, group, session))
        }
        _ => None,
    }
}

/// The option flags `posh attach` / `posh start` accept around their target:
/// `--detach`, `--create` (attach only), and `--kind <anonymous|named>`
/// (design 2026-09-21 §1). One loop serves both sides of the target.
#[derive(Default)]
struct SessionFlags {
    detach: bool,
    create: bool,
    kind: Option<SessionKind>,
}

impl SessionFlags {
    /// Consume the run of recognized flags starting at `args[*i]`, advancing
    /// `*i` past them. `--create` is only a flag when `accept_create`
    /// (attach); `posh start` has no create-or-attach form. A `--kind` with a
    /// missing or unparsable value is an error, never a silent default.
    fn consume(&mut self, args: &[String], i: &mut usize, accept_create: bool) -> Result<()> {
        loop {
            match args.get(*i).map(String::as_str) {
                Some("--detach") => self.detach = true,
                Some("--create") if accept_create => self.create = true,
                Some("--kind") => {
                    let v = args
                        .get(*i + 1)
                        .ok_or_else(|| Error::from("--kind requires a value"))?;
                    self.kind = Some(SessionKind::parse(v).ok_or_else(|| {
                        Error::Msg(format!("--kind: expected anonymous or named, got {v}"))
                    })?);
                    *i += 1;
                }
                _ => return Ok(()),
            }
            *i += 1;
        }
    }
}

/// Parse `attach` args as `[--detach|--create|--kind K]... <name>
/// [--detach|--create|--kind K]... [--] [command...]`. The flags are recognized
/// only as options around the name (either side); a single `--` ends option
/// parsing so the create-command is OPAQUE — it may itself contain
/// `--detach`/`--create`/`--`, matching `posh run` and the remote namespace
/// path. `--create` is FDR 0015's explicit create-or-attach form (clown's
/// migration target); in Phase A it is behaviourally identical to the bare
/// form, which stays create-or-attach. `--kind` is the created session's kind
/// (absent = the caller's default).
fn parse_attach_args(args: &[String]) -> Result<AttachArgs<'_>> {
    let mut flags = SessionFlags::default();
    let mut i = 0;
    flags.consume(args, &mut i, true)?;
    let name = args
        .get(i)
        .ok_or_else(|| Error::from("attach requires a session name"))?;
    i += 1;
    flags.consume(args, &mut i, true)?;
    if args.get(i).map(String::as_str) == Some("--") {
        i += 1;
    }
    Ok(AttachArgs {
        detach: flags.detach,
        create: flags.create,
        kind: flags.kind,
        name,
        command: &args[i..],
    })
}

/// The parse of `posh attach`'s argv (`parse_attach_args`): the flags, the
/// mandatory name, and the opaque create-command after it.
#[derive(Debug, PartialEq, Eq)]
struct AttachArgs<'a> {
    detach: bool,
    create: bool,
    kind: Option<SessionKind>,
    name: &'a str,
    command: &'a [String],
}

/// The parse of `posh start`'s argv (`parse_start_args`): the flags, the
/// OPTIONAL target (`None` = auto-id), and the opaque create-command.
#[derive(Debug, PartialEq, Eq)]
struct StartArgs<'a> {
    detach: bool,
    kind: Option<SessionKind>,
    target: Option<&'a str>,
    command: &'a [String],
}

/// Parse `start` args as `[--detach|--kind K]... [target] [--detach|--kind K]...
/// [--] [command...]`. Unlike attach, the target is OPTIONAL — absent (or a
/// leading `--`) means an auto-id session (`posh start` / `posh start -- cmd`).
/// `--` ends option parsing so the create-command stays opaque. `--kind` absent
/// is `None`: the caller derives it from the target class (`start_kind`).
fn parse_start_args(args: &[String]) -> Result<StartArgs<'_>> {
    let mut flags = SessionFlags::default();
    let mut i = 0;
    flags.consume(args, &mut i, false)?;
    // A `--` here (or the end of args) means "no target": an auto-id session.
    let target = match args.get(i).map(String::as_str) {
        None | Some("--") => None,
        Some(t) => {
            i += 1;
            Some(t)
        }
    };
    flags.consume(args, &mut i, false)?;
    if args.get(i).map(String::as_str) == Some("--") {
        i += 1;
    }
    Ok(StartArgs { detach: flags.detach, kind: flags.kind, target, command: &args[i..] })
}

/// How a `posh start` target resolves. Local targets create through the strict
/// `cmd_start_local`; remote targets probe the host's session list first (the
/// strictness check) and then ride the existing roaming create path.
#[derive(Debug, PartialEq, Eq)]
enum StartClass {
    LocalAuto { group: Option<String> },
    LocalNamed { group: Option<String>, session: String },
    RemoteAuto { user: Option<String>, host: String, group: Option<String> },
    RemoteNamed { user: Option<String>, host: String, group: Option<String>, session: String },
}

/// Classify a `posh start` target. `None` and `:+` (and `:g/+`) mean local
/// auto-id; a bare word or `:name` is a named local session; `host:name` is a
/// named remote session, and `host:+` / `host:g/+` a remote auto-id. A
/// session-less host form (`host:`, or a bare token posh's grammar reads as a
/// host, like `box.com` / `user@box`) is also remote auto-id — no session named
/// means auto-id, exactly as the target-less local form. Bare `+` (no colon) is
/// a literal local name, consistent with the colon-is-the-new-session-sigil
/// rule (canonical new is `:+`).
fn classify_start_target(target: Option<&str>) -> StartClass {
    match target {
        None => StartClass::LocalAuto { group: None },
        Some(t) => match target::Target::parse(t) {
            target::Target::LocalSession { name } => {
                StartClass::LocalNamed { group: None, session: name }
            }
            target::Target::Local { group, session } if session == "+" => {
                StartClass::LocalAuto { group }
            }
            target::Target::Local { group, session } => {
                StartClass::LocalNamed { group, session }
            }
            target::Target::Host { user, host } => {
                StartClass::RemoteAuto { user, host, group: None }
            }
            target::Target::RemoteSession { user, host, group, session } if session == "+" => {
                StartClass::RemoteAuto { user, host, group }
            }
            target::Target::RemoteSession { user, host, group, session } => {
                StartClass::RemoteNamed { user, host, group, session }
            }
        },
    }
}

/// The kind a `posh start` creates: an explicit `--kind` wins, else the
/// target class decides — an auto-id target (`:+`, `host:+`, no target) is
/// anonymous, a named one is named (design 2026-09-21 §1).
fn start_kind(class: &StartClass, explicit: Option<SessionKind>) -> SessionKind {
    explicit.unwrap_or(match class {
        StartClass::LocalAuto { .. } | StartClass::RemoteAuto { .. } => SessionKind::Anonymous,
        StartClass::LocalNamed { .. } | StartClass::RemoteNamed { .. } => SessionKind::Named,
    })
}

/// `posh start`: create a durable session and attach (FDR 0015). Local targets
/// use the strict create (`cmd_start_local`); an auto-id target picks the next
/// free `s-N`. A remote named target probes the host's session list over ssh
/// first — one that already exists errors (the strict-create contract) — then
/// creates through the existing roaming path (`cmd_ssh_session`, whose
/// create-or-attach is safe because the probe just showed the name absent).
/// The probe-then-create pair is not atomic: a session created between the
/// two degrades to an attach (the daemon's `connect_or_create` is idempotent),
/// never an error or a clobber — the strictness is a UX guard, same as `ph`'s
/// resolve. A remote auto-id target is created remote-atomically instead
/// (`start_remote_auto`: the host picks the free `s-N` itself).
///
/// `--ephemeral` (FDR 0011's explicit non-durable opt-out, leading position
/// only) short-circuits all of that: the rest of the argv is the retired
/// bare-host roaming grammar, handed verbatim to the `posh ssh` parser —
/// so `-4`/`-6`/`-p` and a `-- command` keep working — and spawns the
/// mosh-style throwaway shell (no daemon, dies with the transport).
fn cmd_start(
    group: &str,
    args: &[String],
    forward_flag: &remote::agent::ForwardFlag,
) -> Result<()> {
    if args.first().map(String::as_str) == Some("--ephemeral") {
        return cmd_start_ephemeral(&args[1..], forward_flag);
    }
    let StartArgs { detach, kind: explicit_kind, target, command: command_slice } =
        parse_start_args(args)?;
    let command = (!command_slice.is_empty()).then(|| command_slice.to_vec());
    let class = classify_start_target(target);
    let kind = start_kind(&class, explicit_kind);
    match class {
        StartClass::LocalAuto { group: g } => {
            let cfg = Config::new(g.as_deref().unwrap_or(group))?;
            let name = session::next_autoid(&cfg)?;
            session::client::cmd_start_local(&cfg, &name, command, detach, kind)
        }
        StartClass::LocalNamed { group: g, session } => {
            let cfg = Config::new(g.as_deref().unwrap_or(group))?;
            session::client::cmd_start_local(&cfg, &session, command, detach, kind)
        }
        StartClass::RemoteAuto { user, host, group: g } => start_remote_auto(
            user,
            host,
            g,
            group,
            &start_remote_extra(detach, command_slice),
            forward_flag,
        ),
        StartClass::RemoteNamed { user, host, group: g, session } => {
            let probe_group = g.as_deref().unwrap_or(group);
            let names = remote_session_names(user.as_deref(), &host, probe_group)?;
            // NOTE: the attach hint is the bare create-or-attach form —
            // `posh attach` is still local-only (remote strict attach is a
            // later FDR 0011 slice), so it must not be recommended here.
            if names.iter().any(|n| n == &session) {
                let dest = ph_dest(user.as_deref(), &host);
                return Err(Error::Msg(format!(
                    "posh start: session {session} already exists on {dest} \
                     (attach with `posh {dest}:{session}`, or `ph`)"
                )));
            }
            cmd_ssh_session(
                user,
                host,
                g,
                group,
                session,
                &start_remote_extra(detach, command_slice),
                forward_flag,
            )
        }
    }
}

/// `posh start --ephemeral`: the explicit throwaway roaming shell (FDR 0011's
/// non-durable opt-out, and the rollback anchor for retiring bare `posh
/// host`). The argv after the flag is exactly the old `posh ssh` grammar; the
/// target must be host-shaped (an ephemeral shell has no session name, and a
/// local shell without a daemon is just your shell).
fn cmd_start_ephemeral(rest: &[String], forward_flag: &remote::agent::ForwardFlag) -> Result<()> {
    let parsed = parse_ssh_args(rest)?;
    match target::Target::parse(parsed.target) {
        target::Target::Host { .. } => cmd_ssh(rest, forward_flag),
        target::Target::RemoteSession { .. } => Err(Error::Msg(format!(
            "posh start --ephemeral: {} names a session — an ephemeral shell has \
             none (drop the :session, or use `posh start {}` for a durable one)",
            parsed.target, parsed.target
        ))),
        target::Target::LocalSession { .. } | target::Target::Local { .. } => Err(Error::Msg(
            format!(
                "posh start --ephemeral: {} is not a host — an ephemeral roaming \
                 shell is remote-only (a local shell without a daemon is just your shell)",
                parsed.target
            ),
        )),
    }
}

/// Rebuild `cmd_ssh_session`'s extra tail from `posh start`/`posh attach`'s
/// parsed args: `[--detach] [-- command...]`, the exact shape
/// `parse_remote_session_extra` reads back on the other side.
fn start_remote_extra(detach: bool, command: &[String]) -> Vec<String> {
    let mut extra: Vec<String> = Vec::new();
    if detach {
        extra.push("--detach".into());
    }
    if !command.is_empty() {
        extra.push("--".into());
        extra.extend_from_slice(command);
    }
    extra
}

/// The FDR 0011 bare-host refusal: a bare `posh <host>` errors with the
/// host's candidate sessions and the new forms, instead of spawning an
/// ephemeral roaming shell. The candidate probe is best-effort — an
/// unreachable host still gets the guidance, just without the list. The
/// interactive form is `ph host:` (the FDR 0016 picker).
fn bare_host_guidance(user: Option<String>, host: String, group: &str) -> Error {
    let dest = ph_dest(user.as_deref(), &host);
    let candidates = match remote_session_names(user.as_deref(), &host, group) {
        Ok(names) if !names.is_empty() => {
            format!("\n  sessions on {dest}: {}", names.join(", "))
        }
        Ok(_) => format!("\n  no sessions on {dest} yet"),
        Err(_) => String::new(),
    };
    Error::Msg(format!(
        "posh: {dest} is a host — durable sessions are the default (FDR 0011){candidates}\n  \
         attach: posh {dest}:<session>   create: posh start {dest}: (auto-id) or ph {dest}:<name>\n  \
         throwaway roaming shell (old behavior): posh start --ephemeral {dest}"
    ))
}

/// Remote auto-id create (`posh start host:` / `host:+`, and `ph host:+`):
/// ask the host to create the next free `s-N` itself — a remote-atomic
/// anonymous `posh start --detach --kind anonymous` answered by the
/// `POSH START` handshake line (design 2026-09-21 §1) — then attach to it
/// (`cmd_ssh_session` create-or-attaches; the session is live, so it
/// attaches). A remote too old for `--kind` fails the exec, and one too old
/// for the handshake answers prose only; both fall back to the old
/// probe-then-attach path (query the names, pick the first free `s-N`; the
/// created kind is then whatever that remote defaults to).
fn start_remote_auto(
    user: Option<String>,
    host: String,
    target_group: Option<String>,
    global_group: &str,
    extra: &[String],
    forward_flag: &remote::agent::ForwardFlag,
) -> Result<()> {
    let grp = target_group.clone().unwrap_or_else(|| global_group.to_string());
    // posh#182: the same dial decision every other ssh spawn makes, so the
    // create reaches exactly the host the subsequent bootstrap will.
    let dest = remote::sshwrap::SshDest::resolve(&ph_dest(user.as_deref(), &host));
    if dest.substituted() {
        util::log_write("info", &dest.describe());
    }
    let batch = !util::is_tty(0);
    let argv = remote_start_argv(&dest, &grp, batch, &remote::sshwrap::forwarded_env_vars());
    let created = std::process::Command::new(&argv[0])
        .args(&argv[1..])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| parse_start_handshake(&String::from_utf8_lossy(&o.stdout)));
    let id = match created {
        Some((id, _kind)) => id,
        None => {
            util::log_write(
                "info",
                "remote start --kind unavailable; falling back to the session-list probe",
            );
            let names = remote_session_names(user.as_deref(), &host, &grp)?;
            first_free_autoid(&names)
                .ok_or_else(|| Error::from("posh start: too many remote sessions"))?
        }
    };
    // The attach that follows is to an anonymous session this front door
    // created: the FDR 0016 stack reads it as anonymous even when the remote
    // daemon predates CAP_SESSION_KIND (cmd_ssh_session records the target).
    picker::next_attach_is_anonymous_create();
    cmd_ssh_session(user, host, target_group, global_group, id, extra, forward_flag)
}

/// `ssh [-o BatchMode=yes] … <dest> "<env prefixes> POSH_HANDSHAKE='1' 'posh'
/// [-g G] 'start' '--detach' '--kind' 'anonymous'"`: the remote-atomic auto-id
/// create (design 2026-09-21 §1). The remote side is ONE shell-quoted command
/// string, not loose argv tokens, because it carries `env_vars` as shell
/// assignment prefixes — `forwarded_env_vars()` in production, injected here
/// so the shape test never reads the process environment. That forwarding is
/// what every other posh-over-ssh spawn does (`sshwrap::remote_command`, the
/// `--detach` spawn): without it the remote `posh start` runs TERM-less and
/// the session shell it daemonizes is born with no TERM at all — no colors,
/// visible character re-echo. `POSH_HANDSHAKE` is the ssh-crossing cookie
/// asking the remote for the `POSH START` handshake line, ordered after the
/// forwarded vars exactly as `remote_command` orders `POSH_AGENT_EXPORT`; the
/// remote picks the free `s-N` itself, and the attach that follows finds it
/// live. Batch mode follows `remote_list_argv`'s rule (non-TTY callers only).
fn remote_start_argv(
    dest: &remote::sshwrap::SshDest,
    group: &str,
    batch: bool,
    env_vars: &[(String, String)],
) -> Vec<String> {
    let mut env = env_vars.to_vec();
    env.push(("POSH_HANDSHAKE".to_string(), "1".to_string()));
    let command = remote::sshwrap::env_prefixed_command(
        &env,
        &remote::sshwrap::posh_tokens(
            group,
            &["start", "--detach", "--kind", "anonymous"].map(String::from),
        ),
    );
    let mut argv: Vec<String> = vec!["ssh".to_string()];
    argv.extend(batch_ssh_opts(batch).iter().map(|s| s.to_string()));
    argv.extend(dest.ssh_args());
    argv.push(dest.target());
    argv.push(command);
    argv
}

/// The ssh options a remote control invocation adds for a non-TTY caller:
/// `BatchMode=yes`, so a script or completion never hangs on a prompt. An
/// interactive caller runs without it so a first contact can accept the host
/// key (posh#182).
fn batch_ssh_opts(batch: bool) -> &'static [&'static str] {
    if batch {
        &["-o", "BatchMode=yes"]
    } else {
        &[]
    }
}

/// The `POSH START <version> <name> <kind>` handshake line
/// (`session::client::start_handshake_line`), scanned line by line past any
/// motd noise the way `LineScraper` scans for `POSH CONNECT`. `None` when no
/// such line is present — the prose-only answer of a remote that predates
/// the handshake, the caller's cue to fall back. A version we cannot parse
/// is `None` too; extra trailing fields from a newer version are ignored.
fn parse_start_handshake(stdout: &str) -> Option<(String, SessionKind)> {
    stdout.lines().find_map(|l| {
        let rest = l.strip_prefix("POSH START ")?;
        let mut f = rest.split_whitespace();
        let _version: u32 = f.next()?.parse().ok()?;
        let name = f.next()?.to_string();
        let kind = SessionKind::parse(f.next()?)?;
        Some((name, kind))
    })
}

/// How a `ph` target token resolves (FDR 0015). The colon is the sole
/// local-vs-host discriminator (a no-colon token is always local); `+` after the
/// colon is the new-session sigil. The picker forms (bare `ph`, `ph host:`)
/// open the FDR 0016 chooser.
#[derive(Debug, PartialEq, Eq)]
enum PhRoute {
    PickerAll,
    PickerHost { user: Option<String>, host: String },
    HostNeedsSession { user: Option<String>, host: String },
    LocalNew { group: Option<String> },
    LocalResolve { group: Option<String>, session: String },
    RemoteNew { user: Option<String>, host: String, group: Option<String> },
    RemoteResolve {
        user: Option<String>,
        host: String,
        group: Option<String>,
        session: String,
    },
}

/// Render a `ph` destination for a message: `user@host` or bare `host`.
fn ph_dest(user: Option<&str>, host: &str) -> String {
    match user {
        Some(u) => format!("{u}@{host}"),
        None => host.to_string(),
    }
}

/// Parse a `ph` target token (FDR 0015). The colon is the local-vs-host
/// discriminator: a plain bare word is a local session, while a token posh reads
/// as a *host* (`box.com`, `user@host`, IPv6) needs a `:session` — a trailing
/// `:` (`host:`) is the host-scoped picker, a bare host-looking token is a
/// forgotten-session hint (routed cleanly rather than through `posh start`).
fn ph_parse(token: Option<&str>) -> PhRoute {
    let Some(t) = token else {
        return PhRoute::PickerAll;
    };
    match target::Target::parse(t) {
        target::Target::LocalSession { name } => {
            PhRoute::LocalResolve { group: None, session: name }
        }
        target::Target::Local { group, session } if session == "+" => {
            PhRoute::LocalNew { group }
        }
        target::Target::Local { group, session } => PhRoute::LocalResolve { group, session },
        // `host:` (trailing colon) is the host-scoped picker (FDR 0016); a bare
        // host-looking token forgot its `:session`.
        target::Target::Host { user, host } if t.ends_with(':') => {
            PhRoute::PickerHost { user, host }
        }
        target::Target::Host { user, host } => PhRoute::HostNeedsSession { user, host },
        target::Target::RemoteSession { user, host, group, session } if session == "+" => {
            PhRoute::RemoteNew { user, host, group }
        }
        target::Target::RemoteSession { user, host, group, session } => {
            PhRoute::RemoteResolve { user, host, group, session }
        }
    }
}

/// Parse `ph` argv: an optional `-g GROUP` plus at most one target token.
fn parse_ph_args(argv: &[String]) -> Result<(String, Option<&str>)> {
    let mut group = std::env::var("POSH_GROUP").unwrap_or_else(|_| "default".to_string());
    let mut token = None;
    let mut i = 0;
    while i < argv.len() {
        match argv[i].as_str() {
            "-g" | "--group" => {
                group = argv
                    .get(i + 1)
                    .ok_or_else(|| Error::from("--group requires a value"))?
                    .clone();
                i += 2;
            }
            t if token.is_none() => {
                token = Some(t);
                i += 1;
            }
            _ => return Err(Error::from("ph: too many arguments")),
        }
    }
    Ok((group, token))
}

/// `ph`: the FDR 0015 front-door. Resolves a target and routes to `posh start`
/// (absent) or `posh attach` (present); the picker forms open the FDR 0016
/// chooser on a terminal and error with the candidates off one.
fn cmd_ph(argv: &[String]) -> Result<()> {
    let (group, token) = parse_ph_args(argv)?;
    dispatch_ph(ph_parse(token), &group)
}

/// Run one resolved `ph` route. The picker routes (bare `ph`, `ph host:`)
/// open the FDR 0016 chooser and re-enter here with the chosen target's
/// route, so a selection attaches exactly as typing it would.
fn dispatch_ph(route: PhRoute, group: &str) -> Result<()> {
    match route {
        PhRoute::PickerAll => cmd_ph_picker(None, group),
        PhRoute::PickerHost { user, host } => cmd_ph_picker(Some((user, host)), group),
        PhRoute::HostNeedsSession { user, host } => {
            let dest = ph_dest(user.as_deref(), &host);
            Err(Error::Msg(format!(
                "ph: `{dest}` is a host with no session — use `ph {dest}:session` \
                 (a durable session on that host)"
            )))
        }
        PhRoute::LocalNew { group: g } => {
            cmd_start(g.as_deref().unwrap_or(group), &[], &remote::agent::ForwardFlag::Unset)
        }
        PhRoute::LocalResolve { group: g, session } => {
            let grp = g.as_deref().unwrap_or(group);
            let cfg = Config::new(grp)?;
            let path = cfg.socket_path(&session)?;
            // Existing (and live) ⇒ attach; absent or stale ⇒ strict create. This
            // is the load-bearing routing: ph calls attach ONLY on a live session,
            // so it stays correct with the strict-attach default (Phase B).
            if session::session_socket_exists(&path) && !session::socket_is_dead(&path) {
                cmd_attach(
                    grp,
                    std::slice::from_ref(&session),
                    &remote::agent::ForwardFlag::Unset,
                )
            } else {
                cmd_start(
                    grp,
                    std::slice::from_ref(&session),
                    &remote::agent::ForwardFlag::Unset,
                )
            }
        }
        PhRoute::RemoteNew { user, host, group: g } => {
            start_remote_auto(user, host, g, group, &[], &remote::agent::ForwardFlag::Unset)
        }
        PhRoute::RemoteResolve { user, host, group: g, session } => {
            // Create-or-attach on the host: the bootstrap resolves the host
            // itself (posh#182), so no probe round-trip is needed.
            cmd_ssh_session(user, host, g, group, session, &[], &remote::agent::ForwardFlag::Unset)
        }
    }
}

/// The picker forms of `ph` (FDR 0016 top-level chooser): list, choose,
/// attach. Non-TTY invocations keep FDR 0011's discipline and error with the
/// candidate targets; so does a renderer too old to draw the picker.
fn cmd_ph_picker(scope: Option<(Option<String>, String)>, group: &str) -> Result<()> {
    let title = match &scope {
        Some((user, host)) => format!("{} on {}", picker::TITLE, ph_dest(user.as_deref(), host)),
        None => remote::palette_view::picker_title(&picker::stack_view()),
    };
    let rows = picker::rows(scope, group)?;
    let candidates = || picker::candidates(&rows);
    if !util::is_tty(libc::STDIN_FILENO) || !util::is_tty(libc::STDOUT_FILENO) {
        return Err(Error::Msg(format!(
            "ph: the picker needs a terminal; candidates: {}",
            candidates()
        )));
    }
    match remote::palette::choose_standalone(&title, picker::rows_json(&rows), picker::EMPTY)? {
        remote::palette::Choice::Action { method, params } if method == "session.switch" => {
            let target = params
                .get("target")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| Error::from("ph: picker selection carried no target"))?;
            dispatch_ph(ph_parse(Some(target)), group)
        }
        remote::palette::Choice::Action { method, .. } => {
            Err(Error::Msg(format!("ph: unexpected picker action {method}")))
        }
        remote::palette::Choice::Cancelled => Ok(()),
        remote::palette::Choice::Unsupported => Err(Error::Msg(format!(
            "ph: this posh-palette predates the session picker (rebuild the toolset); \
             candidates: {}",
            candidates()
        ))),
    }
}

fn cmd_history(group: &str, args: &[String]) -> Result<()> {
    let mut name: Option<&str> = None;
    let mut vt = false;
    for arg in args {
        match arg.as_str() {
            "--vt" => vt = true,
            other if name.is_none() => name = Some(other),
            _ => {}
        }
    }
    let name = name.ok_or_else(|| Error::from("history requires a session name"))?;
    session::cmd_history(&Config::new(group)?, name, vt)
}

fn cmd_server(args: &[String]) -> Result<()> {
    let mut rest = args;
    // Accept the mosh-server-style `new` verb.
    if rest.first().map(|s| s.as_str()) == Some("new") {
        rest = &rest[1..];
    }
    let mut port_range: Option<(u16, u16)> = None;
    let mut family = Family::Auto;
    let mut command: Option<Vec<String>> = None;
    // Agent forwarding (FDR 0004): the ssh bootstrap appends a bare `-A` to
    // `posh-server new` exactly when the client resolved forwarding on (C4 —
    // the policy stays client-side; the server only learns the outcome). The
    // server then stands up the agent endpoint and exports SSH_AUTH_SOCK.
    let mut agent_forward = false;
    // posh#161: the client's stable-path export request rides as an env
    // prefix rather than a flag (`SshOptions::agent_export`) — read once here
    // and scrubbed, so it is threaded explicitly like `-A` and never leaks
    // into the session shell's inherited environment.
    let agent_export = remote::sshwrap::agent_export_requested();
    std::env::remove_var(remote::sshwrap::AGENT_EXPORT_ENV);
    if agent_export {
        // Acknowledge on the handshake stream (before `POSH CONNECT`, which
        // ends the client's parse) so the client can tell an honoring server
        // from one that silently ignored the prefix — an old client ignores
        // this line just as an old server ignores the prefix.
        println!("{}", remote::sshwrap::AGENT_EXPORT_ACK_LINE);
    }
    // RFC 0011 §6: `--channels` selects the channel-envelope protocol.
    let mut channels = false;
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "-p" | "--port" => {
                let value = rest
                    .get(i + 1)
                    .ok_or_else(|| Error::from("-p requires PORT[:PORT2]"))?;
                port_range = Some(parse_port_range(value)?);
                i += 2;
            }
            flag @ ("-4" | "-6") => {
                family = Family::from_flag(flag).expect("matched flag");
                i += 1;
            }
            "-A" | "--forward-agent" => {
                agent_forward = true;
                i += 1;
            }
            // RFC 0011 §6: the client selected the channel-envelope protocol
            // out of band on the bootstrap invocation. Without this flag the
            // server speaks the baseline (unenveloped) protocol.
            "--channels" => {
                channels = true;
                i += 1;
            }
            // The single-model frame relay bootstrap (RFC 0008 §3): flags
            // always precede the `relay` verb, so port_range/family/agent_forward
            // are fully parsed by the time we branch. Everything after `relay` is
            // the relay verb's own `-g GROUP SESSION [-- cmd]`.
            "relay" => {
                return cmd_server_relay(
                    &rest[i + 1..],
                    port_range,
                    family,
                    agent_forward,
                    channels,
                    agent_export,
                );
            }
            // The per-destination mux remote peer (M2 of
            // docs/plans/2026-07-28-connection-mux-endpoint-design.md):
            // agent channels + the session channel table. `agent` is the M1
            // name, kept as an alias for the zero-session case during
            // transition. Like `relay`, flags precede the verb; pre-verb
            // `--channels`/`-A` are accepted-and-ignored — the envelope is
            // this peer's only wire and it IS agent forwarding.
            "mux" | "agent" => {
                return cmd_server_agent(&rest[i + 1..], port_range, family);
            }
            "--" => {
                let cmd: Vec<String> = rest[i + 1..].to_vec();
                command = (!cmd.is_empty()).then_some(cmd);
                break;
            }
            other => return Err(Error::Msg(format!("unknown server option {other}"))),
        }
    }
    remote::server::run(port_range, family, command, agent_forward, channels, agent_export)
}

/// The `relay` server verb (RFC 0008 §3): the single-model frame relay. Parses
/// `-g GROUP SESSION [-- cmd...]`, stands up the same transport as
/// [`remote::server::run`] via `bootstrap_transport`, then runs the relay as a
/// lossy frame client of the session daemon (creating the session if needed).
/// Unlike the legacy bootstrap there is no inner `posh attach` / second PTY — the
/// daemon is the single frame producer. `args` starts AFTER the `relay` token.
fn cmd_server_relay(
    args: &[String],
    port_range: Option<(u16, u16)>,
    family: Family,
    agent_forward: bool,
    channels: bool,
    agent_export: bool,
) -> Result<()> {
    let mut group = "default".to_string();
    let mut session: Option<String> = None;
    let mut command: Option<Vec<String>> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-g" | "--group" => {
                group = args
                    .get(i + 1)
                    .ok_or_else(|| Error::from("relay -g requires a group"))?
                    .clone();
                i += 2;
            }
            "--" => {
                // The create-command for a freshly created session, opaque after
                // the separator (mirrors the `posh-server new --` handling).
                let cmd: Vec<String> = args[i + 1..].to_vec();
                command = (!cmd.is_empty()).then_some(cmd);
                break;
            }
            other if !other.starts_with('-') => {
                if session.is_some() {
                    return Err(Error::Msg(format!("relay: unexpected extra argument {other}")));
                }
                session = Some(other.to_string());
                i += 1;
            }
            other => return Err(Error::Msg(format!("unknown relay option {other}"))),
        }
    }
    let session = session.ok_or_else(|| Error::from("relay requires a session name"))?;
    let Some(conn) = remote::server::bootstrap_transport(port_range, family)? else {
        return Ok(()); // the detached parent
    };
    let cfg = Config::new(&group)?;
    remote::relay::run(conn, &cfg, &session, command, agent_forward, channels, agent_export)
}

/// The `agent` server verb (M1 of
/// docs/plans/2026-07-28-connection-mux-endpoint-design.md): the agent-only
/// remote for the per-destination mux endpoint — no PTY, no shell, no
/// session; agent channels + the FDR 0014 election only, always enveloped.
/// `--client-id <id>` is required: it names the remote endpoint socket
/// (`agent/mux-<id>.sock`) and is what the election identifies this client
/// host by. `--channels` is IMPLIED — agent channels do not exist unenveloped
/// (RFC 0011 §5), so the flag carries no information here — and is
/// accepted-and-ignored rather than rejected, so the client can build one
/// uniform bootstrap tail. `args` starts AFTER the `agent` token.
fn cmd_server_agent(
    args: &[String],
    port_range: Option<(u16, u16)>,
    family: Family,
) -> Result<()> {
    let mut client_id: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--client-id" => {
                client_id = Some(
                    args.get(i + 1)
                        .ok_or_else(|| Error::from("agent --client-id requires an id"))?
                        .clone(),
                );
                i += 2;
            }
            "--channels" => i += 1, // implied; tolerated for a uniform tail
            other => return Err(Error::Msg(format!("unknown agent option {other}"))),
        }
    }
    let client_id =
        client_id.ok_or_else(|| Error::from("agent requires --client-id <id>"))?;
    remote::server::run_agent_only(port_range, family, &client_id)
}

fn parse_port_range(s: &str) -> Result<(u16, u16)> {
    let parse = |v: &str| -> Result<u16> {
        v.parse::<u16>()
            .map_err(|_| Error::Msg(format!("invalid port number ({v})")))
    };
    let (low, high) = match s.split_once(':') {
        Some((l, h)) => (parse(l)?, parse(h)?),
        None => {
            let p = parse(s)?;
            (p, p)
        }
    };
    if low == 0 || low > high {
        return Err(Error::Msg(format!("invalid port range ({s})")));
    }
    Ok((low, high))
}

fn cmd_client(args: &[String]) -> Result<()> {
    let mut family = Family::Auto;
    let mut positional: Vec<&String> = Vec::new();
    for arg in args {
        if let Some(f) = Family::from_flag(arg) {
            family = f;
        } else {
            positional.push(arg);
        }
    }
    let (host, port) = match positional.as_slice() {
        [host, port] => (
            host.as_str(),
            port.parse::<u16>()
                .map_err(|_| Error::Msg(format!("invalid port ({port})")))?,
        ),
        _ => return Err(Error::from("usage: posh client [-4|-6] <host> <port>")),
    };
    // The raw `posh client` subcommand carries no forwarding policy (it's the
    // low-level transport entrypoint); agent forwarding is resolved on the
    // `posh host:session` path. Off here. No bootstrap either, so no channel
    // selection (RFC 0011 §6) — baseline.
    remote::client::run(host, port, family, None, false, None)
}

/// `posh [user@]host:[group/]session` (RFC 0001 §2): attach to (creating
/// if needed) a persistent session on the host, transported over the
/// roaming UDP connection. Composes the two halves of posh: the remote
/// command is `posh-server new -- posh [-g GROUP] attach SESSION
/// [command...]`, so persistence lives in the remote session daemon and
/// this transport pair stays disposable.
///
/// A leading `--detach` requests a DETACHED spawn (#67): create-or-ensure the
/// session on the host and return promptly, WITHOUT standing up the roaming
/// transport. The session keeps running as a daemon on the host (the remote
/// analog of local `posh attach --detach`); a later foreground
/// `posh host:group/session` attaches to that same session. This is the
/// fire-and-return primitive a remote session-manager worker (spinclass
/// FDR 0006, clown) maps onto.
///
/// The group resolves from the target (`host:group/session`) if given, else
/// the global `-g`/$POSH_GROUP — uniform with the group-scoped remote list
/// (#66) and the local `:session` path, so a grouped worker can use either
/// `posh -g G host:id` or `posh host:G/id`.
fn cmd_ssh_session(
    user: Option<String>,
    host: String,
    target_group: Option<String>,
    global_group: &str,
    session: String,
    extra: &[String],
    forward_flag: &remote::agent::ForwardFlag,
) -> Result<()> {
    let (detached, command) = parse_remote_session_extra(extra);
    let group = effective_remote_group(target_group.as_deref(), global_group);
    let dest = match &user {
        Some(u) => format!("{u}@{host}"),
        None => host,
    };
    // FDR 0016: the viewport is now here, and whatever it was in goes on the
    // stack (`entered` is one operation — arriving and leaving cannot be
    // recorded separately).
    picker::entered(&picker::target_for(Some(&dest), group, &session));
    if detached {
        // Detached spawn (#67): no transport, so no agent endpoint — execute
        // the inner `posh attach --detach` directly over ssh and return. This
        // path is untouched by the relay bootstrap (there is no transport to
        // relay); it always uses the inner-attach argv. posh#165: it always
        // asks for the stable agent-path export (and so runs `-a`) — the
        // foreground attach that follows brings the endpoint claiming it.
        let inner = remote_session_argv(group, &session, true, command);
        let opts = remote::sshwrap::SshOptions {
            family: Family::Auto,
            port_range: None,
            agent_source: None,
            real_ssh_agent_forward: None,
            channels: remote::sshwrap::channels_selected(),
            connect_timeout_secs: None,
            control_path: None,
            agent_export: true,
        };
        return remote::sshwrap::run_detached(&dest, &inner, &opts);
    }
    // Take over the terminal NOW (FDR 0019): the alt screen is posh's from
    // this point, with the establish modal up, across the mux endpoint
    // ensure (a cold one bootstraps ssh, detached), the session open, and —
    // on the fallback — the foreground ssh, which the modal then hosts
    // interactively. `None` off a tty: every path below keeps its
    // pre-takeover behavior. Dropped at return: rmcup + the captured stderr
    // replayed (every warning printed meanwhile lands on the primary screen).
    let mut takeover = remote::connect_progress::Takeover::begin(&picker::target_for(
        Some(&dest),
        group,
        &session,
    ));
    // M2 session sharing (POSH_MUX_SESSIONS, default ON since 2026-09-03;
    // `=0` opts out): the attach rides the mux daemon's one connection as a
    // session channel — no ssh bootstrap, no per-invocation transport; agent
    // forwarding stays the endpoint's.
    // Any failure (endpoint unreachable, open refused, transport error)
    // falls THROUGH to the unchanged per-invocation path below, which
    // re-ensures the endpoint for M1 agent ownership on its own — so a
    // failed session open never strands forwarding. A forwarding-off
    // invocation rides M2 too: it ensures a SESSION-ONLY endpoint
    // (`agent_source: None`) rather than skipping, since carrying the
    // session channel is worth an endpoint even with no agent to forward.
    if remote::mux::mux_selected() && remote::mux::mux_sessions_selected() {
        let agent_source = resolve_agent_source(forward_flag);
        let target = group.map_or_else(|| session.clone(), |g| format!("{g}/{session}"));
        // posh#198: a cold endpoint's bootstrap ssh runs in the takeover's
        // modal (its prompt answered there, once) and seeds the daemon;
        // a warm endpoint — or no takeover — seeds nothing.
        let seeded = match takeover.as_mut() {
            Some(t) => remote::mux::seed_cold_endpoint(&dest, Family::Auto, None, t),
            None => Ok(None),
        };
        match seeded
            .and_then(|seed| {
                remote::mux::ensure_mux(remote::mux::EndpointRequest {
                    dest: dest.clone(),
                    family: Family::Auto,
                    port_range: None,
                    agent_source,
                    seed,
                })
            })
            .and_then(|handle| handle.open_session(&target))
        {
            Ok(transport) => {
                let handoff = takeover
                    .as_mut()
                    .map(remote::connect_progress::Takeover::handoff);
                match remote::client::run_over_mux(transport, &dest, handoff) {
                    // The exit status was noted for `run()` to exit with.
                    Ok(_) => return Ok(()),
                    // A close BEFORE any frame arrived (the remote
                    // refused/failed the channel after the local grant)
                    // or no frame within the connect timeout (the daemon
                    // mid-reconnect) — fall through to the per-invocation
                    // path, like every other establishment failure. The
                    // takeover stays; its modal is re-raised for the
                    // next attempt.
                    Err(e) if mux_establish_failed(&e) => {
                        warn_mux_fallback(&e);
                        if let Some(t) = takeover.as_mut() {
                            t.ensure_modal();
                        }
                    }
                    Err(e) => return Err(e),
                }
            }
            Err(e) if bootstrap_ssh_timed_out(&e) => return Err(bootstrap_timeout_error(&e, &dest)),
            Err(e) => warn_mux_fallback(&e),
        }
    }
    // Foreground roaming attach. Resolve agent forwarding (flag > env >
    // default-on), then the mux gate (POSH_MUX, default ON since the FDR
    // 0014 promotion; `=0` opts out): when selected AND forwarding resolved
    // on, the per-destination mux endpoint
    // owns agent forwarding — ensured BEFORE the session bootstrap — and the
    // session's own connection runs with forwarding off (no `-A`, no
    // per-session srv endpoint). The handle holds this invocation's session
    // ref until the function returns (Drop = auto-unref); any ensure failure
    // falls back to per-connection forwarding exactly as before.
    let (agent_source, mux_ref) = remote::mux::apply_mux_gate(
        remote::mux::mux_selected(),
        resolve_agent_source(forward_flag),
        |source| {
            remote::mux::ensure_mux(remote::mux::EndpointRequest {
                dest: dest.clone(),
                family: Family::Auto,
                port_range: None,
                agent_source: Some(source.to_path_buf()),
                seed: None,
            })
        },
    );
    let opts = remote::sshwrap::SshOptions {
        family: Family::Auto,
        port_range: None,
        agent_source,
        real_ssh_agent_forward: None,
        channels: remote::sshwrap::channels_selected(),
        connect_timeout_secs: None,
        control_path: None,
        // posh#161: the endpoint owns forwarding ⇒ the session still gets
        // agent/sock, and the bootstrap ssh runs -a (see the field's doc).
        // Keyed on the endpoint FORWARDING an agent, not merely existing: a
        // session-only endpoint's agent/sock answers every request FAIL.
        agent_export: remote::mux::session_agent_export(mux_ref.as_ref()),
    };
    // Bootstrap selection (RFC 0008 §3): the single-model relay by default;
    // `POSH_RELAY=0` forces the legacy Architecture-A inner-`posh attach`
    // composition (byte-identical to the pre-relay wire). The runtime
    // `Tag::Output` fallback (a frames-off/pre-frames daemon) is handled
    // server-side inside the relay, so a relay bootstrap works against either.
    let tail = foreground_server_tail(relay_enabled(), group, &session, command);
    remote::sshwrap::run(&dest, &tail, &opts, takeover.as_mut())
}

/// The single-model relay is the default bootstrap; `POSH_RELAY=0` forces the
/// legacy Architecture-A inner-`posh attach` composition (RFC 0008 §3
/// client-side rollback). Any other value (or unset) keeps the relay.
fn relay_enabled() -> bool {
    relay_gate(std::env::var("POSH_RELAY").ok().as_deref())
}

/// `POSH_RELAY` as a pure default-on gate (posh#154): `0`/`false`/`off`/`no`,
/// trimmed and case-insensitive, select the legacy composition.
fn relay_gate(value: Option<&str>) -> bool {
    util::parse_default_on_gate(value)
}

/// The `posh-server new` tail for the foreground `host:session` bootstrap, chosen
/// by `relay` (RFC 0008 §3). The RELAY tail is `relay [-g G] SESSION [-- cmd]`
/// (the relay creates the session itself, so the create-command rides after its
/// own `--`); the LEGACY tail is the pre-relay `-- posh [-g G] attach SESSION
/// [cmd]` inner argv, with a leading `--` the caller now owns (see
/// `remote::sshwrap::remote_command`). Factored out (pure) so the selection is
/// unit-tested without touching `$POSH_RELAY` (global, racy under parallel tests).
fn foreground_server_tail(
    relay: bool,
    group: Option<&str>,
    session: &str,
    command: &[String],
) -> Vec<String> {
    if relay {
        remote_relay_argv(group, session, command)
    } else {
        let mut tail = vec!["--".to_string()];
        tail.extend(remote_session_argv(group, session, false, command));
        tail
    }
}

/// The relay bootstrap tail `relay [-g GROUP] SESSION [-- command...]` (RFC 0008
/// §3). `-g` is omitted for the default group (matching `effective_remote_group`/
/// `remote_session_argv`); the create-command rides after the relay's own `--`
/// (the relay creates via `connect_or_create`, so there is no inner `attach`).
fn remote_relay_argv(group: Option<&str>, session: &str, command: &[String]) -> Vec<String> {
    let mut argv: Vec<String> = vec!["relay".into()];
    if let Some(g) = group {
        argv.push("-g".into());
        argv.push(g.into());
    }
    argv.push(session.into());
    if !command.is_empty() {
        argv.push("--".into());
        argv.extend_from_slice(command);
    }
    argv
}

/// Splits the post-target args of `posh host:[group/]session ...` into
/// `(detached, command)`. A leading `--detach` requests a detached spawn
/// (#67); a single leading `--` separator (after the optional `--detach`) is
/// consumed so the rest is the opaque create-command, mirroring `posh run`.
fn parse_remote_session_extra(extra: &[String]) -> (bool, &[String]) {
    let detached = extra.first().map(|s| s.as_str()) == Some("--detach");
    let mut command = if detached { &extra[1..] } else { extra };
    if command.first().map(|s| s.as_str()) == Some("--") {
        command = &command[1..];
    }
    (detached, command)
}

/// The inner `posh [-g GROUP] attach SESSION [--create|--detach] [command...]`
/// argv that rides the remote host — under `posh-server new` for the foreground
/// legacy roaming attach, or directly over ssh for a detached spawn (#67). The
/// FOREGROUND inner attach carries `--create` (FDR 0015 Phase B: a bare remote
/// attach is strict, so create-or-attach must be explicit — safe because Phase A
/// `--create` is deployed fleet-wide before Phase B). `--detach` is its own
/// create-or-ensure and needs no `--create`. The flag lands after SESSION, where
/// the remote `posh attach` recognizes it, and before the create-command.
fn remote_session_argv(
    group: Option<&str>,
    session: &str,
    detached: bool,
    command: &[String],
) -> Vec<String> {
    let mut argv: Vec<String> = vec!["posh".into()];
    if let Some(g) = group {
        argv.push("-g".into());
        argv.push(g.into());
    }
    argv.push("attach".into());
    argv.push(session.into());
    if detached {
        argv.push("--detach".into());
    } else {
        argv.push("--create".into());
    }
    argv.extend_from_slice(command);
    argv
}

/// The effective remote group for `posh [-g G] host:[group/]session`: an
/// explicit target group (`host:group/session`) wins, else the global
/// `-g`/$POSH_GROUP. "default" resolves to None so the inner argv omits `-g`
/// (the remote's own default), matching the group-scoped list path (#66).
fn effective_remote_group<'a>(
    target_group: Option<&'a str>,
    global_group: &'a str,
) -> Option<&'a str> {
    let group = target_group.unwrap_or(global_group);
    (group != "default").then_some(group)
}

/// The ssh argv behind `posh list host:` (separated for testability). A
/// non-default `group` is threaded as `posh -g GROUP list <format_flag>` so
/// the remote probe is scoped to that group (#66); the default group injects
/// no `-g`, leaving the pre-#66 wire shape unchanged. `batch` adds
/// `BatchMode=yes` — for a non-TTY caller (a script, a completion) that
/// must never hang on a prompt; an interactive caller runs without it so a
/// first contact can accept the host key (posh#182: the tailnet-IP fallback
/// dials an address ssh has never seen, and batch mode could only fail it).
/// `control` (`POSH_SSH_SHARE`) makes the probe start — or reuse — the
/// posh-owned ssh master the endpoint bootstrap then rides.
fn remote_list_argv(
    dest: &remote::sshwrap::SshDest,
    group: &str,
    format_flag: &str,
    batch: bool,
    control: Option<&std::path::Path>,
) -> Vec<String> {
    let mut ssh_opts: Vec<String> = batch_ssh_opts(batch).iter().map(|s| s.to_string()).collect();
    if let Some(path) = control {
        ssh_opts.extend(remote::sshwrap::control_args(path));
    }
    let ssh_opts: Vec<&str> = ssh_opts.iter().map(String::as_str).collect();
    remote::sshwrap::remote_posh_argv(
        dest,
        &ssh_opts,
        &[],
        group,
        &["list".to_string(), format_flag.to_string()],
    )
}

/// Run a remote `posh list` over ssh and return its stdout, forwarding the
/// remote's stderr on failure — the shared fetch behind the name probe
/// (`--short`) and the rich table listing (`--json`).
fn remote_list_output(
    user: Option<&str>,
    host: &str,
    group: &str,
    format_flag: &str,
) -> Result<String> {
    // posh#182: the same dial decision every other ssh spawn makes (ssh
    // config, then the resolver, then the tailnet), so a probe reaches
    // exactly the host the subsequent bootstrap will.
    let dest = remote::sshwrap::SshDest::resolve(&ph_dest(user, host));
    if dest.substituted() {
        util::log_write("info", &dest.describe());
    }
    let batch = !util::is_tty(0);
    // Only an interactive probe (the `ph host:` picker, a typed `posh list
    // host:`) leaves a shared master behind for the attach that follows; a
    // completion or script never starts a background ssh.
    let control = if batch {
        None
    } else {
        remote::sshwrap::shared_control_path()
    };
    let argv = remote_list_argv(&dest, group, format_flag, batch, control.as_deref());
    let out = std::process::Command::new(&argv[0])
        .args(&argv[1..])
        .output()
        .map_err(|e| Error::Msg(format!("ssh: {e}")))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        use std::io::Write;
        let _ = std::io::stderr().write_all(&out.stderr);
        Err(Error::Msg(format!(
            "remote list failed on {}",
            dest.describe()
        )))
    }
}

/// The pasteable RemoteSession target for one remote-listed name. A
/// non-default group carries its `group/` segment so the name resolves back to
/// the same group (Target::parse: `host:group/session`); default-group names
/// stay bare (`host:name`).
fn remote_list_line(prefix: &str, group: &str, name: &str) -> String {
    if group == "default" {
        format!("{prefix}:{name}")
    } else {
        format!("{prefix}:{group}/{name}")
    }
}

/// Fetch a remote host's session names via `posh list --short` over ssh
/// (group-scoped like the list path). Forwards the remote's stderr on failure.
/// Shared by `cmd_list_remote`, `ph host:+` auto-id slot selection, and the
/// start/attach strictness probes.
fn remote_session_names(user: Option<&str>, host: &str, group: &str) -> Result<Vec<String>> {
    Ok(remote_list_output(user, host, group, "--short")?
        .lines()
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect())
}

/// The first free `s-N` auto-id not present in `used` — the remote sibling of
/// `session::next_autoid`, for `ph host:+`. `None` past the 999 cap.
fn first_free_autoid(used: &[String]) -> Option<String> {
    (1..1000u32)
        .map(|i| format!("s-{i}"))
        .find(|c| !used.iter().any(|u| u == c))
}

/// `posh list host:` — the remote listing. `--short` keeps the pasteable
/// name-per-line shape (what the completion and auto-id probes parse);
/// `--json` passes the remote's own JSON through verbatim (the host's
/// listing, names unprefixed — a script wanting targets uses --short); the
/// default renders the SAME mesa table as the local listing, each NAME the
/// full pasteable target.
fn cmd_list_remote(
    user: Option<String>,
    host: String,
    group: &str,
    format: ListFormat,
    include_system: bool,
) -> Result<()> {
    let prefix = ph_dest(user.as_deref(), &host);
    match format {
        ListFormat::Short => {
            for name in remote_session_names(user.as_deref(), &host, group)? {
                println!("{}", remote_list_line(&prefix, group, &name));
            }
            Ok(())
        }
        ListFormat::Json => {
            print!(
                "{}",
                remote_list_output(user.as_deref(), &host, group, "--json")?
            );
            Ok(())
        }
        ListFormat::Complete => {
            // `name<TAB>summary` from the remote; prefix only the NAME (before
            // the tab) so each line pastes back as `host:name` with its
            // summary intact for the completion description column.
            for line in remote_list_output(user.as_deref(), &host, group, "--complete")?.lines() {
                let (name, summary) = line.split_once('\t').unwrap_or((line, ""));
                println!("{}\t{summary}", remote_list_line(&prefix, group, name));
            }
            Ok(())
        }
        ListFormat::Default => {
            let json = remote_list_output(user.as_deref(), &host, group, "--json")?;
            session::render_remote_list(
                &format!("{prefix}:"),
                &json,
                |name| remote_list_line(&prefix, group, name),
                include_system,
            )
        }
    }
}

const SSH_USAGE: &str =
    "usage: posh start --ephemeral [-4|-6] [-a|-A] [-p PORT[:PORT2]] [user@]host [-- command...]";

/// Parsed `posh ssh` argv. Pure and side-effect-free so the grammar is
/// unit-tested without spawning ssh — mirrors `parse_attach_args`.
struct SshArgs<'a> {
    family: Family,
    port_range: Option<String>,
    /// The real-ssh agent-forward flag: `Some(true)` = `-A`, `Some(false)` =
    /// `-a`, `None` = neither given.
    real_ssh_agent_forward: Option<bool>,
    target: &'a str,
    /// The remaining create-command, with any leading `--` separator already
    /// stripped.
    remote_cmd: &'a [String],
}

fn parse_ssh_args(args: &[String]) -> Result<SshArgs<'_>> {
    let mut family = Family::Auto;
    let mut port_range: Option<String> = None;
    let mut real_ssh_agent_forward: Option<bool> = None;
    let mut target: Option<&str> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            flag @ ("-4" | "-6") => {
                family = Family::from_flag(flag).expect("matched flag");
                i += 1;
            }
            // Real ssh agent-forwarding flags, passed through verbatim to the
            // bootstrap `ssh` process (FDR 0004 §Limitations) — distinct from
            // posh's own `-a`/`-A` forwarding on the roaming path above.
            "-a" => {
                real_ssh_agent_forward = Some(false);
                i += 1;
            }
            "-A" => {
                real_ssh_agent_forward = Some(true);
                i += 1;
            }
            "-p" | "--port" => {
                let value = args.get(i + 1).ok_or_else(|| Error::from(SSH_USAGE))?;
                parse_port_range(value)?; // validate locally before passing on
                port_range = Some(value.clone());
                i += 2;
            }
            "--" => {
                i += 1;
                break;
            }
            _ if target.is_none() => {
                target = Some(&args[i]);
                i += 1;
            }
            _ => break,
        }
    }
    let target = target.ok_or_else(|| Error::from(SSH_USAGE))?;
    let mut remote_cmd = &args[i..];
    if remote_cmd.first().map(|s| s.as_str()) == Some("--") {
        remote_cmd = &remote_cmd[1..];
    }
    Ok(SshArgs {
        family,
        port_range,
        real_ssh_agent_forward,
        target,
        remote_cmd,
    })
}

/// Resolves the real-ssh `-a`/`-A` flag parsed from `posh ssh` argv to the
/// bootstrap ssh's actual forwarding decision: `-A` defaults ON, matching the
/// roaming paths' best-effort default (FDR 0004 §Interface — posh targets are
/// overwhelmingly the user's own hosts); `-a` opts out for this connection;
/// an explicit `-A` is accepted too but is a no-op spelling of the default.
/// posh#161: when the mux endpoint OWNS forwarding there is no default of
/// our own — `None`, and `sshwrap::ssh_args` derives `-a` from the export
/// request (`SshOptions::agent_export`); an explicit flag still wins.
fn resolve_real_ssh_agent_forward(flag: Option<bool>, mux_owned: bool) -> Option<bool> {
    flag.or_else(|| (!mux_owned).then_some(true))
}

// The ephemeral roaming shell (mosh form), reachable only through
// `posh start --ephemeral` since FDR 0011 retired the bare-host and `posh
// ssh` spellings. It honors posh agent forwarding like `host:session`
// (`forward` is the global loop's `-a`/`-A` resolution); an in-args
// `-a`/`-A` is the REAL ssh flag on the bootstrap (FDR 0004 §Limitations).
fn cmd_ssh(args: &[String], forward: &remote::agent::ForwardFlag) -> Result<()> {
    let SshArgs {
        family,
        port_range,
        real_ssh_agent_forward,
        target,
        remote_cmd,
    } = parse_ssh_args(args)?;
    // Take over the terminal first (FDR 0019), as `host:session` does: the
    // establish modal spans the endpoint ensure and hosts the bootstrap ssh.
    let mut takeover = remote::connect_progress::Takeover::begin(target);
    // Resolve agent forwarding for the roaming shell.
    // POSH_MUX (default ON since the FDR 0014 promotion; `=0` opts out):
    // with forwarding resolved on, the
    // per-destination mux endpoint owns forwarding for this invocation — the
    // handle holds the session ref until return (Drop = auto-unref) — and
    // the roaming connection itself forwards nothing; any ensure failure
    // falls back to per-connection forwarding exactly as before.
    let (agent_source, mux_ref) = remote::mux::apply_mux_gate(
        remote::mux::mux_selected(),
        resolve_agent_source(forward),
        |source| {
            remote::mux::ensure_mux(remote::mux::EndpointRequest {
                dest: target.to_string(),
                family,
                port_range: port_range.clone(),
                agent_source: Some(source.to_path_buf()),
                seed: None,
            })
        },
    );
    // posh#161: the endpoint owning forwarding ⇒ the session still gets
    // agent/sock and the bootstrap ssh runs -a (see `SshOptions::agent_export`).
    // "Owns forwarding" means it HAS an agent source, not merely that an
    // endpoint exists — a session-only one forwards nothing.
    let mux_owned = remote::mux::session_agent_export(mux_ref.as_ref());
    let opts = remote::sshwrap::SshOptions {
        family,
        port_range,
        agent_source,
        real_ssh_agent_forward: resolve_real_ssh_agent_forward(real_ssh_agent_forward, mux_owned),
        channels: remote::sshwrap::channels_selected(),
        connect_timeout_secs: None,
        control_path: None,
        agent_export: mux_owned,
    };
    // The server tail is caller-owned now (RFC 0008 §3): a bare host runs
    // `posh-server new [flags]` with `-- command...` only when a command was
    // given — the same wire shape as before, just with the `--` supplied here.
    let mut tail: Vec<String> = Vec::new();
    if !remote_cmd.is_empty() {
        tail.push("--".into());
        tail.extend_from_slice(remote_cmd);
    }
    remote::sshwrap::run(target, &tail, &opts, takeover.as_mut())
}

/// `posh list`'s flag shape: format, watch mode, and the watch interval.
/// Pure so the combinations are unit-tested: `--watch` renders the
/// interactive table only (a machine format alongside it is an error),
/// `--interval N` needs `--watch` and clamps to >= 1 s.
fn parse_list_args(args: &[String]) -> Result<(ListFormat, bool, u64)> {
    let format = if args.iter().any(|a| a == "--json" || a == "-j") {
        ListFormat::Json
    } else if args.iter().any(|a| a == "--short") {
        ListFormat::Short
    } else if args.iter().any(|a| a == "--complete") {
        ListFormat::Complete
    } else {
        ListFormat::Default
    };
    let watch = args.iter().any(|a| a == "--watch" || a == "-w");
    if watch && format != ListFormat::Default {
        return Err(Error::from(
            "--watch renders the interactive table (drop --json/--short/--complete)",
        ));
    }
    let mut interval: u64 = 2;
    if let Some(pos) = args.iter().position(|a| a == "--interval") {
        if !watch {
            return Err(Error::from("--interval needs --watch"));
        }
        interval = args
            .get(pos + 1)
            .and_then(|v| v.parse::<u64>().ok())
            .ok_or_else(|| Error::from("usage: posh list --watch --interval <seconds>"))?
            .max(1);
    }
    Ok((format, watch, interval))
}

/// `posh list --watch [--interval N]` (#125): the session table re-rendered
/// on an interval in the
/// alternate screen (the FDR 0002 terminfo-aware smcup/rmcup pair). `q` or
/// Ctrl-C quits, `r` refreshes immediately; a resize is picked up on the
/// next render (the table reads the width each pass). Cbreak, not raw:
/// per-key input while the renderers' plain `\n` output stays intact.
fn cmd_list_watch(group: &str, interval_secs: u64, include_system: bool) -> Result<()> {
    if !util::is_tty(libc::STDOUT_FILENO) || !util::is_tty(libc::STDIN_FILENO) {
        return Err(Error::from("--watch needs a terminal"));
    }
    let cfg = Config::new(group)?;
    let cbreak = pty::CbreakMode::enable(libc::STDIN_FILENO)?;
    let _ = util::write_all_retry(libc::STDOUT_FILENO, &remote::display::open(), 1000);
    let result = list_watch_loop(&cfg, interval_secs, include_system);
    let _ = util::write_all_retry(libc::STDOUT_FILENO, &remote::display::close(), 1000);
    drop(cbreak);
    result
}

fn list_watch_loop(cfg: &Config, interval_secs: u64, include_system: bool) -> Result<()> {
    use std::io::{Read as _, Write as _};
    loop {
        // Clear + home; the one-shot renderers then print into the alt
        // screen exactly as they would to a fresh terminal.
        print!("\x1b[2J\x1b[H");
        session::cmd_list(cfg, ListFormat::Default, include_system)?;
        print!("\n[watch: q quit, r refresh, every {interval_secs}s]");
        std::io::stdout().flush().ok();

        let deadline = util::now_ms() + interval_secs * 1000;
        'tick: loop {
            let now = util::now_ms();
            if now >= deadline {
                break 'tick;
            }
            let mut fds = [util::pollfd(libc::STDIN_FILENO, libc::POLLIN)];
            match util::poll(&mut fds, (deadline - now).min(1000) as i32) {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }
            if fds[0].revents & libc::POLLIN != 0 {
                let mut b = [0u8; 64];
                let n = std::io::stdin().lock().read(&mut b).unwrap_or(0);
                for &c in &b[..n] {
                    match c {
                        // q, or Ctrl-C arriving as a byte (ISIG is off so
                        // the alt-screen teardown stays ours).
                        b'q' | b'Q' | 3 => return Ok(()),
                        b'r' | b'R' => break 'tick,
                        _ => {}
                    }
                }
            }
        }
    }
}

/// `posh mux <verb>` — the per-destination mux endpoint surface (FDR 0014 /
/// RFC 0011 §6). `ls` is the #156 soak instrument: one status line per
/// endpoint under the mux dir, stale sockets flagged.
fn cmd_mux(args: &[String]) -> Result<()> {
    match args.first().map(String::as_str) {
        Some("ls" | "list" | "l") => {
            // `--raw`: the daemons' verbatim status one-liners (every field,
            // greppable) — the soak / triage shape. Default: the mesa table
            // over both the endpoints this host dials and the peers it
            // serves (RFC 0013 §4).
            if args.iter().any(|a| a == "--raw") {
                print!("{}", remote::mux::mux_ls()?);
                print!("{}", remote::mux::endpoint_status_ls()?);
                Ok(())
            } else {
                remote::mux_ls::render()
            }
        }
        _ => Err(Error::from("usage: posh mux ls [--raw]")),
    }
}

/// `posh agent <verb>` — the forwarded agent as THIS host sees it (posh#273).
/// `status` prints one line: whether the agent works now and, if not, why,
/// with the time it last served a request. Exit status 1 when it does not
/// work, so a script can gate on it.
fn cmd_agent(args: &[String]) -> Result<()> {
    match args.first().map(String::as_str) {
        Some("status" | "st") => {
            if !remote::agent_status::cmd_status()? {
                std::process::exit(1);
            }
            Ok(())
        }
        Some("keep") => cmd_agent_keep(&args[1..]),
        _ => Err(Error::from(
            "usage: posh agent status | posh agent keep [user@]host [DURATION|off]",
        )),
    }
}

const KEEP_USAGE: &str = "usage: posh agent keep [user@]host [DURATION|off]  (DURATION: 90m, 8h, 1h30m; default 8h)";

/// What `posh agent keep` was asked to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeepWhat {
    /// Keep for this many ms from now.
    For(u64),
    Off,
}

/// The arguments after `agent keep`: a host (as `-N` reads one), then a
/// duration, `off`, or nothing (8h).
fn parse_keep_args(args: &[String]) -> Result<(String, KeepWhat)> {
    let (target, what) = match args {
        [target] => (target, KeepWhat::For(remote::mux::DEFAULT_KEEP_MS)),
        [target, off] if off == "off" => (target, KeepWhat::Off),
        [target, duration] => (
            target,
            KeepWhat::For(remote::mux::parse_keep_duration(duration).map_err(Error::Msg)?),
        ),
        _ => return Err(Error::from(KEEP_USAGE)),
    };
    let dest = match target::Target::parse(target) {
        target::Target::Host { user, host } => ph_dest(user.as_deref(), &host),
        // A bare word is a host, as it is to ssh; `:` and the like are not.
        target::Target::LocalSession { name } if !name.is_empty() && !name.contains(':') => name,
        _ => {
            return Err(Error::Msg(format!(
                "agent keep takes a host, not a session\n{KEEP_USAGE}"
            )))
        }
    };
    Ok((dest, what))
}

/// `posh agent keep` (FDR 0014, posh#273): keep agent service on for a host
/// with no window open, until a time, or end that now. A cold endpoint's
/// bootstrap ssh runs here in the foreground, so its prompts are answered.
fn cmd_agent_keep(args: &[String]) -> Result<()> {
    use remote::mux::{KeepAck, KeepOutcome};
    let (dest, what) = parse_keep_args(args)?;
    if !remote::mux::mux_selected() {
        return Err(Error::from(
            "the keep is a state of the mux endpoint, which POSH_MUX=0 turns off; nothing is kept",
        ));
    }
    let duration_ms = match what {
        KeepWhat::For(ms) => ms,
        KeepWhat::Off => 0,
    };
    // Every endpoint already running for the host answers for itself (an
    // attach with -4 has its own); one is started only when none runs.
    let mut outcomes: Vec<(String, Result<KeepOutcome>)> =
        remote::mux::keep_running(&dest, duration_ms)?;
    if outcomes.is_empty() && what != KeepWhat::Off {
        // Refuse before any ssh prompt when there is no agent to keep.
        let Some(agent_source) = resolve_agent_source(&remote::agent::ForwardFlag::Unset) else {
            return Err(Error::Msg(format!(
                "there is no agent here to keep ($SSH_AUTH_SOCK unset, or $POSH_FORWARD_AGENT \
                 off); nothing is kept on {dest}"
            )));
        };
        let seed = remote::mux::seed_cold_endpoint_foreground(&dest, Family::Auto, None)?;
        let outcome = remote::mux::keep_new(
            remote::mux::EndpointRequest {
                dest: dest.clone(),
                family: Family::Auto,
                port_range: None,
                agent_source: Some(agent_source),
                seed,
            },
            duration_ms,
        );
        outcomes.push((dest.clone(), outcome));
    }
    if outcomes.is_empty() {
        println!("posh: nothing is kept on {dest}");
        return Ok(());
    }
    let several = outcomes.len() > 1;
    let mut failed = false;
    for (key, outcome) in outcomes {
        let on = if several { format!("{dest} (endpoint {key})") } else { dest.clone() };
        match (what, outcome) {
            (KeepWhat::For(ms), Ok(KeepOutcome::Answered(KeepAck::Kept { until_ms }))) => println!(
                "posh: the agent is kept on {on} until {} ({}); end it with: posh agent keep {dest} off",
                remote::mux::utc_ms_label(until_ms),
                keep_duration_label(ms)
            ),
            (KeepWhat::Off, Ok(KeepOutcome::Answered(KeepAck::Ended { was_kept: true }))) => println!(
                "posh: the keep on {on} has ended; the agent is served there only while a window is open"
            ),
            (KeepWhat::Off, Ok(KeepOutcome::Answered(KeepAck::Ended { was_kept: false })))
            | (_, Ok(KeepOutcome::NoEndpoint)) => println!("posh: nothing is kept on {on}"),
            (_, Ok(KeepOutcome::Answered(KeepAck::Refused { text }))) => {
                eprintln!("posh: {text}; nothing is kept on {on}");
                failed = true;
            }
            (_, Ok(KeepOutcome::Answered(other))) => {
                eprintln!("posh: the endpoint for {on} answered {other:?}, which this posh did not ask for");
                failed = true;
            }
            (_, Err(e)) => {
                eprintln!("posh: {e}");
                failed = true;
            }
        }
    }
    if failed {
        return Err(Error::Msg(format!("agent keep on {dest} did not fully succeed (see above)")));
    }
    Ok(())
}

/// `5400000` → `1h30m`: a keep duration as the user would type it.
fn keep_duration_label(ms: u64) -> String {
    let secs = ms / 1000;
    let parts = [(secs / 86_400, 'd'), (secs % 86_400 / 3_600, 'h'), (secs % 3_600 / 60, 'm'), (secs % 60, 's')];
    parts
        .iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, u)| format!("{n}{u}"))
        .collect()
}

/// Whether a mux-session attach error means the channel was never
/// established — closed by the remote before any frame, or timed out waiting
/// for the first one (the daemon mid-reconnect) — so the per-invocation
/// bootstrap is the right next move. Any other error (a real close after
/// frames flowed) is final.
fn mux_establish_failed(e: &Error) -> bool {
    let text = e.to_string();
    text.contains("before establishing") || text.contains("not established")
}

/// Whether an endpoint bootstrap failed because ssh gave up connecting (its
/// ConnectTimeout, on the TCP connect or the banner exchange). ssh reports
/// it only as text, which the bootstrap error carries as its stderr tail
/// (`startup_failure`); "Operation timed out" is the macOS wording.
fn bootstrap_ssh_timed_out(e: &Error) -> bool {
    let text = e.to_string();
    text.contains("Connection timed out") || text.contains("Operation timed out")
}

/// The final error for a timed-out endpoint bootstrap (posh#290): no second
/// ssh, which would start the same handshake from zero, and the lever.
fn bootstrap_timeout_error(e: &Error, dest: &str) -> Error {
    Error::Msg(format!(
        "{e}\nposh: the ssh to {dest} did not connect within POSH_MUX_CONNECT_TMOUT \
         (default 60 s); not retrying with a second ssh. On a slow link raise it, \
         for example POSH_MUX_CONNECT_TMOUT=180"
    ))
}

/// The M2 fallback warning, durable for the soak (#156): greppable in the
/// debug log when a sink is armed (`grep mux-fallback`), alongside the
/// stderr line the user sees at attach time. The reason is also noted for
/// the fallen-back connection's palette About (posh#168).
fn warn_mux_fallback(e: &Error) {
    let msg = format!(
        "mux session unavailable ({e}); falling back to a per-invocation connection"
    );
    util::log_write("mux-fallback", &msg);
    eprintln!("posh: {msg}");
    remote::client::note_mux_fallback(e.to_string());
}

/// Resolves the local agent socket to forward (FDR 0004) from the CLI flag plus
/// $POSH_FORWARD_AGENT / $SSH_AUTH_SOCK, printing the explicit-`-A`-no-agent
/// warning to stderr. Shared by the `host:session` and bare-`host` roaming
/// paths. Returns the source path when forwarding is on, else None.
fn resolve_agent_source(flag: &remote::agent::ForwardFlag) -> Option<std::path::PathBuf> {
    let (policy, warning) = remote::agent::resolve_forward_policy(
        flag,
        std::env::var("POSH_FORWARD_AGENT").ok().as_deref(),
        std::env::var("SSH_AUTH_SOCK").ok().as_deref(),
    );
    if let Some(w) = warning {
        eprintln!("{w}");
    }
    match policy {
        remote::agent::ForwardPolicy::On { source } => Some(source),
        remote::agent::ForwardPolicy::Off => None,
    }
}

const HELP: &str = "\
NAME
    posh - persistent, roaming terminal sessions

SYNOPSIS
    posh [-g GROUP] <command> [args]
    posh <name>                       (shorthand for: posh attach <name>)
    posh :[group/]session             (explicit local attach)
    posh [user@]host                  (errors with the host's session list;
                                       durable sessions are the default —
                                       FDR 0011. `start --ephemeral` is the
                                       throwaway-shell opt-out.)
    posh [user@]host:[group/]session [--detach] [command...]
                                      (persistent session on the host over
                                       the roaming transport; scp-style —
                                       brackets for IPv6: [fe80::1]:dev.
                                       With --detach, create the session on
                                       the host and return without attaching
                                       — the remote analog of attach --detach.)
    posh -N -L [bind:]port:host:hostport [-L ...] [user@]host
                                      (forward local TCP ports to the host
                                       over the roaming connection, with no
                                       session; FDR 0023.)

GLOBAL OPTIONS
    -L [bind_address:]port:host:hostport
        Forward a local TCP port, as ssh -L does: listen on port on this
        machine (127.0.0.1 unless bind_address says otherwise; an empty
        one or * is every address) and carry each connection, over the
        host's roaming connection, to host:hostport as the REMOTE host
        reaches it. Repeatable. Rides a host:session invocation, or -N.
        A port that cannot be bound is an error and no forward is set up.
        Needs the mux endpoint (not POSH_MUX=0). FDR 0023.

    -N
        No session: set up the -L forwards and stay in the foreground
        until interrupted. The target is a host. Agent forwarding is not
        served to the host while only -N invocations are running.

    -g, --group GROUP
        Session group (default: \"default\", or $POSH_GROUP). Each group is
        a subdirectory of the socket directory.

    --no-init
        Do not take over the terminal's alternate screen on attach/connect
        (mosh --no-init parity; also $POSH_NO_TERM_INIT). The takeover
        sequences normally come from terminfo smcup/rmcup for $TERM,
        falling back to DECSET 1049 when no database entry is found; a
        terminal whose entry defines no alternate screen is never taken
        over. FDR 0002.

    --record FILE
        Tee this session's PTY output into a .castx recording (also
        $POSH_RECORD_FILE). Replay it deterministically with
        `poshterity replay FILE` / `posh rec replay FILE`.

SESSION COMMANDS (local persistence)
    attach [--detach] [--create] [--kind K] <name> [--] [command...]  (alias: a)
        Attach to an EXISTING session; errors if it is absent (use `start`,
        or --create). With --create, create-or-attach (running command,
        default $SHELL, when created). With --detach, ensure the session
        exists, print status, and exit without attaching. --kind
        anonymous|named sets the kind a create makes (default named; a
        live session keeps its own). A `--` ends option
        parsing so the command is taken literally. Detach key: Ctrl-\\.
        Inside a session (POSH_SESSION set) this is the in-place SWITCH
        (FDR 0012): the viewport you typed it in re-homes onto <name>
        instead of nesting a second posh; the same strict/--create
        contract applies (--create creates <name> first, then switches).
        A host:session-shaped name attaches the REMOTE session, with the
        same strict contract (the host's session list is probed first);
        --create/--detach skip the probe. Any other name — dotted words
        included — is a literal local session name.

    start [--detach] [--kind K] [target] [--] [command...]  (alias: s)
        Create a durable session and attach. Errors if a named session
        already exists (use `attach`). With no target (or `:+`), create a
        new auto-id session (s-1, s-2, ...), picked later by its activity
        label. Remote targets work the same way: `host:name` creates a
        named session on the host (strict — errors if it exists there),
        `host:` or `host:+` a remote auto-id. --kind anonymous|named
        overrides the kind derived from the target (auto-id targets are
        anonymous, named ones named). With --detach,
        ensure-and-return (idempotent, like `attach --detach`). Inside a
        session, a local start creates the session and then SWITCHES the
        viewport you typed it in onto it (FDR 0012; no nesting). With
        --ephemeral (first arg), a non-durable throwaway roaming shell
        instead — see REMOTE COMMANDS below.

    list [--short] [-j|--json] [-w|--watch [--interval N]] [--include-system-sessions]  (aliases: ls, l)
        List sessions in the group. On a terminal: NAME, STATUS (dot +
        attached client count), CWD (← start dir when moved), ACTIVITY
        (· echo summary); system sessions only with
        --include-system-sessions. Piped: one field per column, every
        session (mux endpoints have their own table: mux ls).
        --short prints names only; --json prints a
        machine-readable array; --complete prints `name<TAB>summary`
        lines (the RFC 0013 activity label, else the launch command) for
        shell completion — the `ph` fish completion renders the summary
        as each candidate's description. All three stay session-only for
        scripts. --watch re-renders the table every N seconds
        (default 2) in the alternate screen: q quits, r refreshes
        immediately. `list host:` renders a remote host's sessions
        through the same table (names host-prefixed so rows paste back as
        targets); --short/--json/--complete keep their machine shapes there too.

    run <name> [--] <command...>               (alias: r)
        Send a command to a session (created if needed) without attaching.
        Reads the command from stdin when no arguments are given.

    detach [<name>]                            (alias: d)
        Detach all clients from the named session, or from the current
        session ($POSH_SESSION) when no name is given.

    detach-all                                 (alias: da)
        Detach all clients from all sessions in the group.

    status [name]                              (alias: st)
        Print the session's status: daemon build, gates, and every attached
        client's echo model, control (auto/pinned), rtt, and build. With no
        name, the enclosing session ($POSH_SESSION) — the in-session answer
        to: which echo mode am I being viewed through? (RFC 0014)
        --viewport [pid]: a front-door process's own session stack and
        live overlays (RFC 0014 §6); without a pid, the live viewport pids.
        $POSH_VIEWPORT_STATUS=0 keeps a viewport from binding its socket.

    kill [--unless-attached] <name>...         (alias: k)
        Kill a session, its shell, and all attached clients. Accepts
        several names, killing each in turn (best-effort: a missing or
        unresponsive one is reported after the rest are tried). With
        --unless-attached a session that still has attached clients is
        kept (prints `kept session NAME: N client(s) attached`) — the
        switcher's non-forced cleanup (FDR 0016).

    groups                                     (alias: gs)
        List session groups that contain sessions.

    tailnet
        List reachable Tailscale peer names (MagicDNS), one per line — what
        tab-completion offers for tailnet hosts. Empty (and exit 0) when
        tailscale isn't installed or you're not logged in. A tailnet name
        then attaches/connects like any other host (e.g. posh peer:dev).

    history <name> [--vt]                      (alias: hi)
        Print the session's scrollback. Plain text by default; --vt emits
        the escape stream that reconstructs the screen with attributes.

    completions <shell>                        (alias: c)
        Print the completion script for bash, zsh, or fish.

    mux ls [--raw]
        The mux endpoints on this host as a table: the per-destination
        daemons this host dials (role client — their own build, the
        remote's build, state, peer, last-heard age, agent/session channel
        counts, refs, linger) and the peers it serves for other machines'
        agents (role served). A status dot marks live, stale (the daemon
        died without unlinking), and old-generation (a pre-upgrade daemon
        still serving). --raw prints each daemon's verbatim status
        one-liner instead (every field, including congestion) — the
        $POSH_MUX_SESSIONS soak health check and grep target.

    agent status                               (alias: agent st)
        Run on a host a client forwards its agent to: one line saying
        whether the forwarded agent works here now and, if not, why —
        no posh session to this host open on the client (the agent is
        served only while one is, or an agent keep lasts), the link to
        the client lost, another endpoint holding agent/sock, no
        endpoint at all, or SSH_AUTH_SOCK pointing at something that
        fails while posh's agent works — with the time a request was
        last served. Exit status 1 unless it works.

    agent keep [user@]host [DURATION|off]
        Run on the client: keep your agent served on host with no window
        open, for DURATION (90m, 8h, 1h30m; default 8h, at most 7d), so
        work left running there can still sign. Prints when it ends; mux
        ls shows it (KEEP). Again replaces the end; off ends it now. It
        ends with the endpoint, and nothing restores it.

REMOTE COMMANDS (roaming over encrypted UDP)
    server [new] [-p PORT[:PORT2]] [-4|-6] [-- command...]
        Start a remote server: bind a UDP port (default range 60001:60999,
        dual-stack when possible; -4/-6 force a family), print
        \"POSH CONNECT <port> <key>\" on stdout, detach into the
        background, and run the command (default $SHELL) in a PTY.

    client [-4|-6] <host> <port>
        Connect to a posh server. The session key is read from $POSH_KEY
        (never passed on the command line). Keystrokes are echoed
        speculatively (mosh-style prediction; see $POSH_PREDICTION) and
        the screen is updated with minimal diffs.
        Quit sequence: Ctrl-^ then \".\" (Ctrl-^ twice for a literal one).

    start --ephemeral [-4|-6] [-a|-A] [-p PORT[:PORT2]] [user@]host [-- command...]
        The explicit throwaway roaming shell (mosh-style; no session
        daemon, dies with the transport). This replaces the retired bare
        `posh [user@]host` and `posh ssh` forms (FDR 0011: durable
        sessions are the default; a bare host now errors with the
        host's session list). Starts `posh-server new` on the host via
        ssh (forwarding LANG/LC_* and the -p/-4/-6 flags), then
        connects to the address the server reports. The remote host
        needs `posh-server` on its non-interactive PATH. Survives IP
        changes and sleep/resume.
        -a/-A after --ephemeral are real ssh agent-forwarding flags on
        the bootstrap connection; posh's own transport-level forwarding
        resolves from the global -a/-A before the subcommand.

TOOLS
    rec replay <file> [--to-marker NAME] [--dump text|vt|flat]
    rec step <file> --by <granularity> [--n N] [--dump ...]
    rec bless/assert <file> --golden <path> [--at MARKER] [--kind grid|vt|flat]
        Replay a .castx / asciinema .cast v2 recording through the
        in-process posh-term emulator (deterministic; timing is never
        replayed as sleeps). `replay` prints the final screen; `step`
        advances by byte/escape/write/change/frame/marker; `bless`/`assert`
        write and check golden-frame snapshots (a deterministic
        capture-pane). Also the standalone `poshterity` binary, which
        additionally records (`poshterity record -- <cmd>`).

ENVIRONMENT
    POSH_DIR        Socket directory (default: $XDG_RUNTIME_DIR/posh, then
                    $TMPDIR/posh-<uid>, then /tmp/posh-<uid>)
    POSH_GROUP      Default session group
    POSH_SESSION    Set inside sessions to the session name
    POSH_KEY        Remote session key (posh client)
    POSH_PREDICTION
                    Local-echo prediction display: always, never, adaptive
                    (default), or experimental
    POSH_PREDICTION_OVERWRITE
                    When set, predictions overwrite instead of inserting
    POSH_GRAB_MOUSE
                    on/off (default off): when on, the client grabs the
                    wheel on the outer terminal at a bare prompt and turns
                    wheel up/down into arrow keys, so scrolling behaves the
                    same across terminals (kitty otherwise sprays arrows on
                    its own). Costs the outer terminal's click-to-select
                    while active; apps that grab the mouse are unaffected.
    POSH_RELAY      Remote host:session bootstrap selection (default on): the
                    single-model frame relay. POSH_RELAY=0 forces the legacy
                    inner-`posh attach` bootstrap. A relay bootstrap also falls
                    back automatically when the remote daemon does not emit
                    frames, so both interoperate by negotiation.
    POSH_MUX        Per-destination mux endpoint (FDR 0014, default on): one
                    daemon per destination owns agent forwarding; sessions
                    bootstrap with forwarding off. POSH_MUX=0 (or false/off/
                    no) restores per-connection forwarding + the symlink
                    election. Any endpoint failure falls back automatically.
    POSH_SERVER_NETWORK_TMOUT
                    Server exits after N seconds without client contact
                    (0 = never, the default)
    POSH_SERVER_SIGNAL_TMOUT
                    On SIGUSR1, the server exits if the client has been
                    silent for N seconds (0 = never, the default)
    POSH_DEBUG_LOG  Path to a diagnostics log for the roaming remote transport.
                    Opt-in: when set to a writable path, the client and server
                    each append periodic one-line summaries plus #wedge
                    breadcrumbs (5 MB rotation). For the bare host:session form
                    it is forwarded to the remote, so the server logs to that
                    path on the remote host. Unset = no logging.
    POSH_WEDGE_WATCHDOG
                    Client apply-stall watchdog (on by default): a visible
                    model frozen while frames keep arriving auto-captures
                    forensics and forces a resync, once per episode. Set to
                    0/off/false/no to disable.
    POSH_BASE_HISTORY
                    Client retained-base apply (on by default): a Diff anchored
                    at a recently applied frame still applies when output
                    outran the ack round trip, instead of forcing a resync and
                    a Full keyframe per burst. Set to 0/off/false/no to
                    restore the strict same-base rule.
    POSH_SERVER_CMD Full path to the remote posh-server binary to exec over ssh
                    (bare host:session form). Overrides the packaged posh-server
                    on the remote PATH, so a debug/instrumented build can be
                    driven without touching the remote's PATH. A single
                    executable path (shell-quoted on the wire), not a command
                    line. Unset = PATH.

OTHER
    help            Show this help message
    version         Show version
";

#[cfg(test)]
mod tests {
    use super::*;

    /// FDR 0023: `-N` refuses what it cannot mean — no forwards, a session
    /// target, no target — before it touches the network or the endpoint.
    #[test]
    fn forward_only_refuses_bad_invocations_by_name_before_connecting() {
        let flag = remote::agent::ForwardFlag::Unset;
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<String>>();
        let spec = remote::forward::ForwardSpec::parse("5173:127.0.0.1:5173").unwrap();

        let e = cmd_forward_only(&args(&["box"]), &[], &flag).unwrap_err().to_string();
        assert!(e.contains("-N needs at least one -L forward"), "{e}");
        for session_target in ["box:dev", "user@box:grp/dev", ":dev"] {
            let e = cmd_forward_only(&args(&[session_target]), std::slice::from_ref(&spec), &flag)
                .unwrap_err()
                .to_string();
            assert!(e.contains("-N takes a host, not a session"), "{session_target}: {e}");
        }
        for rest in [args(&[]), args(&["box", "extra"])] {
            let e = cmd_forward_only(&rest, std::slice::from_ref(&spec), &flag)
                .unwrap_err()
                .to_string();
            assert!(e.starts_with("usage: posh -N -L"), "{e}");
        }
    }

    /// posh#273: `posh agent keep` reads a host, then a duration (8h when
    /// absent) or `off`, and refuses anything else by name before it
    /// touches an endpoint.
    #[test]
    fn agent_keep_reads_a_host_and_a_duration_or_off() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<String>>();
        assert_eq!(
            parse_keep_args(&args(&["box"])).unwrap(),
            ("box".to_string(), KeepWhat::For(28_800_000))
        );
        assert_eq!(
            parse_keep_args(&args(&["me@box", "90m"])).unwrap(),
            ("me@box".to_string(), KeepWhat::For(5_400_000))
        );
        assert_eq!(
            parse_keep_args(&args(&["box", "off"])).unwrap(),
            ("box".to_string(), KeepWhat::Off)
        );
        for session_target in ["box:dev", ":dev", ":"] {
            let e = parse_keep_args(&args(&[session_target])).unwrap_err().to_string();
            assert!(e.contains("takes a host, not a session"), "{session_target}: {e}");
        }
        let e = parse_keep_args(&args(&["box", "90"])).unwrap_err().to_string();
        assert!(e.contains("not a keep duration"), "{e}");
        for rest in [args(&[]), args(&["box", "8h", "extra"])] {
            let e = parse_keep_args(&rest).unwrap_err().to_string();
            assert!(e.starts_with("usage: posh agent keep"), "{e}");
        }
        assert_eq!(keep_duration_label(28_800_000), "8h");
        assert_eq!(keep_duration_label(5_400_000), "1h30m");
        assert_eq!(keep_duration_label(90_061_000), "1d1h1m1s");
    }

    /// posh#154: `POSH_RELAY` takes the shared off spellings (it used to honour
    /// only an exact `0`); unset, empty and anything else keep the relay.
    #[test]
    fn the_relay_gate_takes_every_shared_off_spelling_and_defaults_on() {
        for off in ["0", "false", "off", "no", " OFF "] {
            assert!(!relay_gate(Some(off)), "{off:?} selects the legacy composition");
        }
        for on in [None, Some(""), Some("1"), Some("relay"), Some("maybe")] {
            assert!(relay_gate(on), "{on:?} keeps the relay");
        }
    }

    /// The build identity is composed exactly once (in `posh_build`), so the
    /// composed `POSH_BUILD` every surface renders and the two parts the wire
    /// carries (`caps::ServerIdent`) can never disagree. A second composition
    /// point creeping back in trips this.
    #[test]
    fn build_is_the_version_and_sha_joined() {
        assert_eq!(
            BUILD,
            format!("{}+{}", env!("POSH_VERSION"), env!("POSH_GIT_SHA"))
        );
        assert!(!env!("POSH_VERSION").is_empty(), "POSH_VERSION not flowed");
        assert!(!env!("POSH_GIT_SHA").is_empty(), "POSH_GIT_SHA not flowed");
    }

    #[test]
    fn port_range_parsing() {
        assert_eq!(parse_port_range("60001").unwrap(), (60001, 60001));
        assert_eq!(parse_port_range("60001:60999").unwrap(), (60001, 60999));
        assert!(parse_port_range("0").is_err());
        assert!(parse_port_range("70000").is_err());
        assert!(parse_port_range("100:50").is_err());
        assert!(parse_port_range("abc").is_err());
    }

    #[test]
    fn remote_list_command_shape() {
        // `posh list box:` from a script runs a BatchMode ssh so a
        // completion-time or script caller can never hang on an auth prompt.
        // The default group injects no `-g`, so the wire shape is unchanged
        // from pre-#66.
        let dest = remote::sshwrap::SshDest::verbatim("user@box");
        assert_eq!(
            remote_list_argv(&dest, "default", "--short", true, None),
            ["ssh", "-o", "BatchMode=yes", "user@box", "posh", "list", "--short"]
                .map(String::from)
        );
        assert_eq!(
            remote_list_argv(
                &remote::sshwrap::SshDest::verbatim("box"),
                "default",
                "--short",
                true,
                None
            )[3],
            "box"
        );
        // The table listing fetches the remote's rich shape with the same
        // wire, only the format flag differing.
        assert_eq!(
            remote_list_argv(&dest, "default", "--json", true, None).last().unwrap(),
            "--json"
        );
        // Interactive (posh#182): no BatchMode, so a first contact can
        // accept the host key; a tailnet-IP substitution rides with its
        // HostKeyAlias exactly as on the bootstrap.
        let aliased = remote::sshwrap::SshDest {
            user: None,
            typed_host: "flac".into(),
            dial_host: "100.96.0.8".into(),
            host_key_alias: Some("flac".into()),
        };
        assert_eq!(
            remote_list_argv(&aliased, "default", "--short", false, None),
            ["ssh", "-o", "HostKeyAlias=flac", "100.96.0.8", "posh", "list", "--short"]
                .map(String::from)
        );
    }

    #[test]
    fn remote_list_starts_the_shared_master_when_given_a_control_path() {
        // POSH_SSH_SHARE (the default): the interactive probe behind the
        // `ph host:` picker starts — or reuses — the posh-owned ssh master,
        // so the endpoint bootstrap after the choice rides the same
        // authenticated connection instead of a second fresh login. The
        // control options sit with the other options, before the target.
        let dest = remote::sshwrap::SshDest::verbatim("box");
        assert_eq!(
            remote_list_argv(
                &dest,
                "default",
                "--json",
                false,
                Some(std::path::Path::new("/run/u/posh/ssh/%C"))
            ),
            [
                "ssh",
                "-o",
                "ControlMaster=auto",
                "-o",
                "ControlPath=/run/u/posh/ssh/%C",
                "-o",
                "ControlPersist=60",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=2",
                "box",
                "posh",
                "list",
                "--json",
            ]
            .map(String::from)
        );
    }

    #[test]
    fn remote_list_threads_nondefault_group() {
        // #66: `posh -g GROUP list host:` must scope the remote probe to
        // GROUP via `posh -g GROUP list --short`, or a session created in a
        // non-default group on the remote is invisible to the probe.
        assert_eq!(
            remote_list_argv(
                &remote::sshwrap::SshDest::verbatim("user@box"),
                "spinclass",
                "--short",
                true,
                None
            ),
            [
                "ssh",
                "-o",
                "BatchMode=yes",
                "user@box",
                "posh",
                "-g",
                "spinclass",
                "list",
                "--short",
            ]
            .map(String::from)
        );
    }

    #[test]
    fn remote_list_line_carries_nondefault_group() {
        // Every printed name must paste back as a valid RemoteSession in the
        // SAME group: default-group names stay bare, non-default names carry
        // the `group/` segment (Target::parse: host:group/session).
        assert_eq!(remote_list_line("box", "default", "dev"), "box:dev");
        assert_eq!(
            remote_list_line("user@box", "spinclass", "id7"),
            "user@box:spinclass/id7"
        );
    }

    #[test]
    fn remote_session_argv_foreground_and_detached() {
        // Foreground attach CREATES (FDR 0015 Phase B): the inner attach carries
        // --create so a strict-attach remote still creates the session.
        assert_eq!(
            remote_session_argv(Some("grp"), "dev", false, &["htop".into()]),
            ["posh", "-g", "grp", "attach", "dev", "--create", "htop"].map(String::from)
        );
        // #67 detached spawn: --detach sits after SESSION, before the command.
        assert_eq!(
            remote_session_argv(Some("spinclass"), "w1", true, &["worker".into(), "--flag".into()]),
            ["posh", "-g", "spinclass", "attach", "w1", "--detach", "worker", "--flag"]
                .map(String::from)
        );
        // No group, no command, detached.
        assert_eq!(
            remote_session_argv(None, "w", true, &[]),
            ["posh", "attach", "w", "--detach"].map(String::from)
        );
    }

    #[test]
    fn remote_relay_argv_group_and_command() {
        // RFC 0008 §3 relay tail: `relay [-g G] SESSION [-- cmd]`. The create-
        // command rides after the relay's own `--` (no inner `attach`).
        assert_eq!(
            remote_relay_argv(Some("grp"), "dev", &["htop".into()]),
            ["relay", "-g", "grp", "dev", "--", "htop"].map(String::from)
        );
        // No group ⇒ no `-g`; no command ⇒ no `--`.
        assert_eq!(
            remote_relay_argv(None, "dev", &[]),
            ["relay", "dev"].map(String::from)
        );
        // Group but no command.
        assert_eq!(
            remote_relay_argv(Some("work"), "w1", &[]),
            ["relay", "-g", "work", "w1"].map(String::from)
        );
    }

    #[test]
    fn server_agent_verb_requires_client_id_and_tolerates_channels() {
        // M1 Task 2 (docs/plans/2026-07-28-mux-endpoint-m1-impl.md): the
        // agent verb's argument contract, all rejected before any transport
        // is stood up. --client-id is required (it names the remote
        // agent/mux-<id>.sock).
        let v = |xs: &[&str]| -> Vec<String> { xs.iter().map(|s| s.to_string()).collect() };
        let err = cmd_server(&v(&["agent"])).unwrap_err();
        assert!(err.to_string().contains("--client-id"), "got: {err}");
        let err = cmd_server(&v(&["agent", "--client-id"])).unwrap_err();
        assert!(err.to_string().contains("--client-id"), "got: {err}");
        // Unknown options after the verb are rejected...
        let err = cmd_server(&v(&["agent", "--bogus"])).unwrap_err();
        assert!(err.to_string().contains("--bogus"), "got: {err}");
        // ...but `--channels` is tolerated on either side of the verb
        // (implied — the envelope is the only wire the agent verb speaks —
        // and accepted rather than rejected so the client builds one uniform
        // bootstrap tail): with it present and no id, parsing still reaches
        // the required-id check rather than tripping on the flag.
        let err = cmd_server(&v(&["--channels", "agent", "--channels"])).unwrap_err();
        assert!(err.to_string().contains("--client-id"), "got: {err}");
    }

    #[test]
    fn foreground_server_tail_relay_vs_legacy() {
        // Relay ON (the default): the single-model relay tail.
        let cmd = vec!["htop".to_string()];
        assert_eq!(
            foreground_server_tail(true, Some("grp"), "dev", &cmd),
            ["relay", "-g", "grp", "dev", "--", "htop"].map(String::from)
        );
        // POSH_RELAY=0: the legacy `-- posh -g GROUP attach SESSION --create [cmd]`
        // tail, its leading `--` caller-owned. The foreground inner attach carries
        // --create (FDR 0015 Phase B: a strict remote must be told to create).
        assert_eq!(
            foreground_server_tail(false, Some("grp"), "dev", &cmd),
            ["--", "posh", "-g", "grp", "attach", "dev", "--create", "htop"].map(String::from)
        );
        // Default group (None) omits `-g` in both bootstraps; no command ⇒ no `--`
        // tail on the relay side.
        assert_eq!(
            foreground_server_tail(true, None, "dev", &[]),
            ["relay", "dev"].map(String::from)
        );
        assert_eq!(
            foreground_server_tail(false, None, "dev", &[]),
            ["--", "posh", "attach", "dev", "--create"].map(String::from)
        );
    }

    #[test]
    fn parse_remote_session_extra_detects_detach_and_strips_separator() {
        let v = |xs: &[&str]| -> Vec<String> { xs.iter().map(|s| s.to_string()).collect() };

        // Plain create-command, no detach: passed through untouched.
        let e = v(&["htop"]);
        assert_eq!(parse_remote_session_extra(&e), (false, &e[..]));

        // #67 spawn form: `--detach -- <command>` (the spinclass/clown shape).
        // The `--detach` is consumed, the `--` separator stripped, command
        // opaque.
        let e = v(&["--detach", "--", "worker", "arg"]);
        let (detached, command) = parse_remote_session_extra(&e);
        assert!(detached);
        assert_eq!(command, &v(&["worker", "arg"])[..]);

        // `--detach` with no create-command.
        let e = v(&["--detach"]);
        assert_eq!(parse_remote_session_extra(&e), (true, &[][..]));

        // Leading `--` without `--detach`: a foreground create-command after
        // the separator (no detach).
        let e = v(&["--", "vim"]);
        let (detached, command) = parse_remote_session_extra(&e);
        assert!(!detached);
        assert_eq!(command, &v(&["vim"])[..]);
    }

    #[test]
    fn parse_attach_args_grammar() {
        let v = |xs: &[&str]| -> Vec<String> { xs.iter().map(|s| s.to_string()).collect() };

        // Name only.
        let a = v(&["dev"]);
        let p = parse_attach_args(&a).unwrap();
        assert!(!p.detach);
        assert_eq!(p.name, "dev");
        assert!(p.command.is_empty());

        // Leading --detach (the form the integration tests and clown use).
        let a = v(&["--detach", "dev", "sleep", "300"]);
        let p = parse_attach_args(&a).unwrap();
        assert!(p.detach);
        assert_eq!(p.name, "dev");
        assert_eq!(p.command, &v(&["sleep", "300"])[..]);

        // Post-name --detach (the remote inner-argv form).
        let a = v(&["dev", "--detach", "worker"]);
        let p = parse_attach_args(&a).unwrap();
        assert!(p.detach);
        assert_eq!(p.name, "dev");
        assert_eq!(p.command, &v(&["worker"])[..]);

        // The #1 fix: a `--` makes the command OPAQUE, so a `--detach` inside
        // it is preserved as a command word, not swallowed as the flag.
        let a = v(&["dev", "--detach", "--", "worker", "--detach"]);
        let p = parse_attach_args(&a).unwrap();
        assert!(p.detach);
        assert_eq!(p.name, "dev");
        assert_eq!(p.command, &v(&["worker", "--detach"])[..]);

        // A `--` separator without `--detach`: opaque command, no detach.
        let a = v(&["dev", "--", "vim", "-u", "NONE"]);
        let p = parse_attach_args(&a).unwrap();
        assert!(!p.detach);
        assert_eq!(p.name, "dev");
        assert_eq!(p.command, &v(&["vim", "-u", "NONE"])[..]);

        // --create parses as a flag on either side of the name (FDR 0015).
        let a = v(&["--create", "dev"]);
        let p = parse_attach_args(&a).unwrap();
        assert!(!p.detach && p.create && p.name == "dev");
        let a = v(&["dev", "--create", "--detach"]);
        let p = parse_attach_args(&a).unwrap();
        assert!(p.detach && p.create && p.name == "dev");

        // Missing name is an error (with or without a leading flag).
        assert!(parse_attach_args(&v(&[])).is_err());
        assert!(parse_attach_args(&v(&["--detach"])).is_err());
    }

    #[test]
    fn parse_attach_args_reads_kind() {
        let v = |xs: &[&str]| -> Vec<String> { xs.iter().map(|s| s.to_string()).collect() };
        let a = v(&["--create", "--kind", "anonymous", "s-1"]);
        let p = parse_attach_args(&a).unwrap();
        assert!(!p.detach && p.create && p.name == "s-1");
        assert_eq!(p.kind, Some(SessionKind::Anonymous));
        // Absent: None (the caller decides the default).
        let a = v(&["dev"]);
        assert_eq!(parse_attach_args(&a).unwrap().kind, None);
        // `--kind` after the name parses too, like --detach.
        let a = v(&["dev", "--kind", "named", "--", "htop"]);
        let p = parse_attach_args(&a).unwrap();
        assert_eq!((p.kind, p.name), (Some(SessionKind::Named), "dev"));
        assert_eq!(p.command, &v(&["htop"])[..]);
        assert!(parse_attach_args(&v(&["--kind", "system", "x"])).is_err());
        assert!(parse_attach_args(&v(&["--kind", "bogus", "x"])).is_err());
        assert!(parse_attach_args(&v(&["--kind"])).is_err());
    }

    #[test]
    fn parse_start_args_grammar() {
        let v = |xs: &[&str]| -> Vec<String> { xs.iter().map(|s| s.to_string()).collect() };
        // No args -> auto-id (no target), no detach, no command.
        let a = v(&[]);
        let p = parse_start_args(&a).unwrap();
        assert!(!p.detach && p.target.is_none() && p.command.is_empty());
        // Leading --detach, still no target.
        let a = v(&["--detach"]);
        let p = parse_start_args(&a).unwrap();
        assert!(p.detach && p.target.is_none() && p.command.is_empty());
        // A leading `--` means "no target"; the rest is an opaque command.
        let a = v(&["--", "vim"]);
        let p = parse_start_args(&a).unwrap();
        assert!(!p.detach && p.target.is_none() && p.command == ["vim"]);
        // Named target, then a command after `--`.
        let a = v(&["dev", "--", "htop"]);
        let p = parse_start_args(&a).unwrap();
        assert!(!p.detach && p.target == Some("dev") && p.command == ["htop"]);
        // --detach around the target.
        let a = v(&["--detach", "dev"]);
        let p = parse_start_args(&a).unwrap();
        assert!(p.detach && p.target == Some("dev") && p.command.is_empty());
    }

    #[test]
    fn parse_start_args_reads_kind() {
        let v = |xs: &[&str]| -> Vec<String> { xs.iter().map(|s| s.to_string()).collect() };
        let a = v(&["--kind", "anonymous", ":+"]);
        let p = parse_start_args(&a).unwrap();
        assert!(!p.detach);
        assert_eq!(p.kind, Some(SessionKind::Anonymous));
        assert_eq!(p.target, Some(":+"));
        assert!(p.command.is_empty());
        // Absent: None (the caller derives it from the target class).
        let a = v(&["dev"]);
        assert_eq!(parse_start_args(&a).unwrap().kind, None);
        // `--kind` after the target parses too, like --detach.
        let a = v(&["dev", "--kind", "named", "--", "htop"]);
        let p = parse_start_args(&a).unwrap();
        assert_eq!((p.kind, p.target), (Some(SessionKind::Named), Some("dev")));
        assert_eq!(p.command, &v(&["htop"])[..]);
        // A leading `--kind` with no target still means auto-id.
        let a = v(&["--detach", "--kind", "anonymous"]);
        let p = parse_start_args(&a).unwrap();
        assert!(p.detach && p.target.is_none() && p.command.is_empty());
        assert_eq!(p.kind, Some(SessionKind::Anonymous));
        // A bad or missing value is an error, not a silent Named.
        assert!(parse_start_args(&v(&["--kind", "system", "x"])).is_err());
        assert!(parse_start_args(&v(&["--kind"])).is_err());
    }

    #[test]
    fn remote_start_argv_creates_detached_anonymous_with_the_handshake_cookie() {
        // The remote side is ONE command string: the client's environment as
        // shell-assignment prefixes (the parity every other posh-over-ssh
        // spawn has — a create that forgets TERM strands the session shell
        // without one), then the handshake cookie, then the quoted posh argv.
        // The env list is injected, never read from the process environment.
        let dest = remote::sshwrap::SshDest::verbatim("box");
        let env = [("TERM", "xterm-kitty"), ("COLORTERM", "truecolor")]
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .to_vec();
        assert_eq!(
            remote_start_argv(&dest, "default", true, &env),
            [
                "ssh",
                "-o",
                "BatchMode=yes",
                "box",
                "TERM='xterm-kitty' COLORTERM='truecolor' POSH_HANDSHAKE='1' \
                 'posh' 'start' '--detach' '--kind' 'anonymous'",
            ]
            .map(String::from)
        );
        // Non-default group splices `-g GRP`; no batch flag for a TTY caller.
        // With no forwarded vars the cookie still leads the command string.
        assert_eq!(
            remote_start_argv(&dest, "grp", false, &[]),
            [
                "ssh",
                "box",
                "POSH_HANDSHAKE='1' 'posh' '-g' 'grp' 'start' '--detach' '--kind' 'anonymous'",
            ]
            .map(String::from)
        );
    }

    #[test]
    fn start_handshake_is_parsed_and_prose_is_not() {
        assert_eq!(
            parse_start_handshake("POSH START 1 s-3 anonymous\nsession \"s-3\" created\n"),
            Some(("s-3".to_string(), SessionKind::Anonymous))
        );
        // Noise before the line (a motd, a warning) is skipped, like LineScraper.
        assert_eq!(
            parse_start_handshake("warning: x\nPOSH START 1 s-12 named\n"),
            Some(("s-12".to_string(), SessionKind::Named))
        );
        // A newer version with extra fields still yields the first three.
        assert_eq!(
            parse_start_handshake("POSH START 2 s-3 anonymous extra=1\n"),
            Some(("s-3".to_string(), SessionKind::Anonymous))
        );
        // Prose alone is an OLD remote (no handshake) — None, so the caller
        // falls back.
        assert_eq!(parse_start_handshake("session \"s-3\" created\n"), None);
        assert_eq!(parse_start_handshake("session \"s-3\" already exists\n"), None);
        assert_eq!(parse_start_handshake(""), None);
        // A version we cannot read is rejected, not guessed.
        assert_eq!(parse_start_handshake("POSH START x s-3 anonymous\n"), None);
    }

    #[test]
    fn start_kind_derives_from_the_target_class() {
        use StartClass::*;
        assert_eq!(start_kind(&LocalAuto { group: None }, None), SessionKind::Anonymous);
        assert_eq!(
            start_kind(&LocalNamed { group: None, session: "dev".into() }, None),
            SessionKind::Named
        );
        assert_eq!(
            start_kind(&RemoteAuto { user: None, host: "box".into(), group: None }, None),
            SessionKind::Anonymous
        );
        assert_eq!(
            start_kind(
                &RemoteNamed { user: None, host: "box".into(), group: None, session: "dev".into() },
                None
            ),
            SessionKind::Named
        );
        // An explicit --kind wins over the derivation.
        assert_eq!(
            start_kind(&LocalAuto { group: None }, Some(SessionKind::Named)),
            SessionKind::Named
        );
    }

    #[test]
    fn classify_start_target_cases() {
        use StartClass::*;
        assert_eq!(classify_start_target(None), LocalAuto { group: None });
        assert_eq!(classify_start_target(Some(":+")), LocalAuto { group: None });
        assert_eq!(
            classify_start_target(Some(":work/+")),
            LocalAuto { group: Some("work".into()) }
        );
        assert_eq!(
            classify_start_target(Some("dev")),
            LocalNamed { group: None, session: "dev".into() }
        );
        // Bare `+` (no colon) is a literal local name; canonical new is `:+`.
        assert_eq!(
            classify_start_target(Some("+")),
            LocalNamed { group: None, session: "+".into() }
        );
        assert_eq!(
            classify_start_target(Some(":work/dev")),
            LocalNamed { group: Some("work".into()), session: "dev".into() }
        );
        // Remote forms: `host:name` is a named remote create; `host:+` (and
        // `host:g/+`) a remote auto-id; a session-less host (`host:`, or a
        // bare token the grammar reads as a host) is auto-id too — no session
        // named means auto-id, like the target-less local form.
        assert_eq!(
            classify_start_target(Some("box:dev")),
            RemoteNamed { user: None, host: "box".into(), group: None, session: "dev".into() }
        );
        assert_eq!(
            classify_start_target(Some("user@box:work/dev")),
            RemoteNamed {
                user: Some("user".into()),
                host: "box".into(),
                group: Some("work".into()),
                session: "dev".into(),
            }
        );
        assert_eq!(
            classify_start_target(Some("box:+")),
            RemoteAuto { user: None, host: "box".into(), group: None }
        );
        assert_eq!(
            classify_start_target(Some("box:work/+")),
            RemoteAuto { user: None, host: "box".into(), group: Some("work".into()) }
        );
        assert_eq!(
            classify_start_target(Some("box:")),
            RemoteAuto { user: None, host: "box".into(), group: None }
        );
        assert_eq!(
            classify_start_target(Some("user@box.com")),
            RemoteAuto { user: Some("user".into()), host: "box.com".into(), group: None }
        );
    }

    #[test]
    fn attach_remote_target_classifies_only_the_full_form() {
        // The full [user@]host:[group/]session form classifies remote…
        assert_eq!(
            attach_remote_target("box:dev"),
            Some((None, "box".into(), None, "dev".into()))
        );
        assert_eq!(
            attach_remote_target("user@box:work/dev"),
            Some((
                Some("user".into()),
                "box".into(),
                Some("work".into()),
                "dev".into()
            ))
        );
        // …and NOTHING else does: bare host-looking tokens, `/`-names, the
        // explicit local form, and a session-less `host:` all stay literal
        // local names — the RFC 0001 explicit-attach escape hatch.
        for literal in ["my.project", "user@box", "a/b", ":dev", "box:", "+"] {
            assert_eq!(attach_remote_target(literal), None, "{literal}");
        }
    }

    #[test]
    fn start_remote_extra_roundtrips_through_parse_remote_session_extra() {
        // The rebuilt tail must read back to exactly the (detach, command)
        // `posh start` parsed — the two functions are a serializer/parser pair.
        let v = |xs: &[&str]| -> Vec<String> { xs.iter().map(|s| s.to_string()).collect() };
        for (detach, command) in [
            (false, v(&[])),
            (true, v(&[])),
            (false, v(&["htop"])),
            (true, v(&["worker", "--serve"])),
        ] {
            let extra = start_remote_extra(detach, &command);
            assert_eq!(
                parse_remote_session_extra(&extra),
                (detach, &command[..]),
                "roundtrip for detach={detach} command={command:?}"
            );
        }
    }

    /// The M2 fallback fires on both never-established shapes — the remote's
    /// early close and the client's first-frame timeout — and on nothing else.
    #[test]
    fn mux_establish_failed_covers_close_and_timeout_only() {
        assert!(mux_establish_failed(&Error::from("mux session closed before establishing: refused")));
        assert!(mux_establish_failed(&Error::from(
            "mux session not established within 15s (mux daemon reconnecting?)"
        )));
        assert!(!mux_establish_failed(&Error::from("mux session closed: daemon exited")));
        assert!(!mux_establish_failed(&Error::from("Timed out waiting for server on UDP port 60001.")));
    }

    /// posh#290: an endpoint bootstrap whose ssh gave up on connecting is
    /// final (a second ssh would start the same slow handshake from zero);
    /// every other failure keeps the per-invocation fallback.
    #[test]
    fn a_bootstrap_ssh_connect_timeout_is_final_and_names_its_lever() {
        let banner = Error::from(
            "did not find posh server startup message (is posh-server on the server's \
             non-interactive PATH?); ssh: Connection timed out during banner exchange",
        );
        let tcp = Error::from("did not find posh server startup message; ssh: ssh: connect to host box port 22: Connection timed out");
        let mac = Error::from("did not find posh server startup message; ssh: ssh: connect to host box port 22: Operation timed out");
        for e in [&banner, &tcp, &mac] {
            assert!(bootstrap_ssh_timed_out(e), "{e}");
            let final_err = bootstrap_timeout_error(e, "box").to_string();
            assert!(final_err.contains("POSH_MUX_CONNECT_TMOUT"), "{final_err}");
            assert!(final_err.contains("box"), "{final_err}");
        }
        let auth = Error::from("did not find posh server startup message; ssh: me@box: Permission denied (publickey).");
        let refused = Error::from("did not find posh server startup message; ssh: ssh: connect to host box port 22: Connection refused");
        let first_frame = Error::from("mux session not established within 15s (mux daemon reconnecting?)");
        for e in [&auth, &refused, &first_frame] {
            assert!(!bootstrap_ssh_timed_out(e), "{e}");
        }
    }

    #[test]
    fn ph_parse_cases() {
        use PhRoute::*;
        assert_eq!(ph_parse(None), PickerAll);
        // A plain bare word is local.
        assert_eq!(
            ph_parse(Some("web")),
            LocalResolve { group: None, session: "web".into() }
        );
        // A no-colon host-looking token needs a session (guide cleanly rather
        // than route it through posh start's remote classifier).
        assert_eq!(
            ph_parse(Some("box.com")),
            HostNeedsSession { user: None, host: "box.com".into() }
        );
        assert_eq!(
            ph_parse(Some("sasha@flac.ts.example.com")),
            HostNeedsSession {
                user: Some("sasha".into()),
                host: "flac.ts.example.com".into()
            }
        );
        // `:+` / `:g/+` -> local new.
        assert_eq!(ph_parse(Some(":+")), LocalNew { group: None });
        assert_eq!(
            ph_parse(Some(":work/+")),
            LocalNew { group: Some("work".into()) }
        );
        // `:name` -> local resolve.
        assert_eq!(
            ph_parse(Some(":dev")),
            LocalResolve { group: None, session: "dev".into() }
        );
        // `host:` (trailing colon) -> picker; `host:+` -> remote new;
        // `host:session` -> remote resolve.
        assert_eq!(
            ph_parse(Some("box:")),
            PickerHost { user: None, host: "box".into() }
        );
        assert_eq!(
            ph_parse(Some("box:+")),
            RemoteNew { user: None, host: "box".into(), group: None }
        );
        assert_eq!(
            ph_parse(Some("user@box:g/dev")),
            RemoteResolve {
                user: Some("user".into()),
                host: "box".into(),
                group: Some("g".into()),
                session: "dev".into()
            }
        );
    }

    #[test]
    fn first_free_autoid_skips_used_slots() {
        assert_eq!(first_free_autoid(&[]), Some("s-1".into()));
        assert_eq!(
            first_free_autoid(&["s-1".into(), "s-2".into(), "other".into()]),
            Some("s-3".into())
        );
        // A gap is filled: s-1 is free even when s-2 is taken.
        assert_eq!(first_free_autoid(&["s-2".into()]), Some("s-1".into()));
    }

    #[test]
    fn parse_ssh_args_grammar() {
        let v = |xs: &[&str]| -> Vec<String> { xs.iter().map(|s| s.to_string()).collect() };

        // Bare host, no flags.
        let a = v(&["box"]);
        let parsed = parse_ssh_args(&a).unwrap();
        assert_eq!(parsed.family, Family::Auto);
        assert_eq!(parsed.port_range, None);
        assert_eq!(parsed.real_ssh_agent_forward, None);
        assert_eq!(parsed.target, "box");
        assert!(parsed.remote_cmd.is_empty());

        // `-A` before the host: real-ssh explicit enable (github: posh ssh -A/-a).
        let a = v(&["-A", "box"]);
        let parsed = parse_ssh_args(&a).unwrap();
        assert_eq!(parsed.real_ssh_agent_forward, Some(true));
        assert_eq!(parsed.target, "box");

        // `-a`: real-ssh explicit disable, distinct from `-A`.
        let a = v(&["-a", "box"]);
        let parsed = parse_ssh_args(&a).unwrap();
        assert_eq!(parsed.real_ssh_agent_forward, Some(false));
        assert_eq!(parsed.target, "box");

        // `-A` after the host (order-independent, like -4/-6/-p).
        let a = v(&["box", "-A"]);
        let parsed = parse_ssh_args(&a).unwrap();
        assert_eq!(parsed.real_ssh_agent_forward, Some(true));
        assert_eq!(parsed.target, "box");

        // No `-a`/`-A` at all: None, distinct from either explicit flag.
        let a = v(&["box"]);
        let parsed = parse_ssh_args(&a).unwrap();
        assert_eq!(parsed.real_ssh_agent_forward, None);

        // Combines with -4/-6/-p and a trailing command.
        let a = v(&["-A", "-6", "-p", "60100:60200", "box", "--", "htop"]);
        let parsed = parse_ssh_args(&a).unwrap();
        assert_eq!(parsed.family, Family::Inet6);
        assert_eq!(parsed.port_range, Some("60100:60200".to_string()));
        assert_eq!(parsed.real_ssh_agent_forward, Some(true));
        assert_eq!(parsed.target, "box");
        assert_eq!(parsed.remote_cmd, &v(&["htop"])[..]);

        // Missing target is an error.
        assert!(parse_ssh_args(&v(&["-A"])).is_err());
        assert!(parse_ssh_args(&v(&[])).is_err());
    }

    #[test]
    fn resolve_real_ssh_agent_forward_defaults_on() {
        // No -a/-A given: default is on (-A), matching the roaming paths'
        // best-effort default (FDR 0004 §Interface).
        assert_eq!(resolve_real_ssh_agent_forward(None, false), Some(true));
        // Explicit -a opts out.
        assert_eq!(resolve_real_ssh_agent_forward(Some(false), false), Some(false));
        // Explicit -A is a no-op spelling of the default.
        assert_eq!(resolve_real_ssh_agent_forward(Some(true), false), Some(true));
        // posh#161: the mux endpoint owning forwarding leaves no default of
        // ours (None — sshwrap derives -a from the export request); an
        // explicit flag still wins either way.
        assert_eq!(resolve_real_ssh_agent_forward(None, true), None);
        assert_eq!(resolve_real_ssh_agent_forward(Some(true), true), Some(true));
        assert_eq!(resolve_real_ssh_agent_forward(Some(false), true), Some(false));
    }

    #[test]
    fn parse_list_args_shapes() {
        let a = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(matches!(
            parse_list_args(&a(&[])).unwrap(),
            (ListFormat::Default, false, 2)
        ));
        assert!(matches!(
            parse_list_args(&a(&["--json"])).unwrap(),
            (ListFormat::Json, false, _)
        ));
        assert!(matches!(
            parse_list_args(&a(&["--watch"])).unwrap(),
            (ListFormat::Default, true, 2)
        ));
        assert!(matches!(
            parse_list_args(&a(&["-w", "--interval", "7"])).unwrap(),
            (_, true, 7)
        ));
        // A zero interval would busy-loop; clamp to 1 s.
        assert!(matches!(
            parse_list_args(&a(&["--watch", "--interval", "0"])).unwrap(),
            (_, true, 1)
        ));
        // Watch renders the interactive table only; machine formats and a
        // bare/garbled --interval are rejected, not silently ignored.
        assert!(parse_list_args(&a(&["--watch", "--json"])).is_err());
        assert!(parse_list_args(&a(&["--watch", "--short"])).is_err());
        assert!(parse_list_args(&a(&["--interval", "5"])).is_err());
        assert!(parse_list_args(&a(&["--watch", "--interval"])).is_err());
        assert!(parse_list_args(&a(&["--watch", "--interval", "x"])).is_err());
    }

    #[test]
    fn effective_remote_group_target_wins_then_global_then_default() {
        // An explicit target group (host:group/session) beats the global -g.
        assert_eq!(effective_remote_group(Some("work"), "spinclass"), Some("work"));
        // No target group: fall back to the global -g/$POSH_GROUP (#66 list
        // and the session forms now agree on the source).
        assert_eq!(effective_remote_group(None, "spinclass"), Some("spinclass"));
        // "default" from either source omits -g (the remote's own default),
        // matching the list path's wire shape.
        assert_eq!(effective_remote_group(None, "default"), None);
        assert_eq!(effective_remote_group(Some("default"), "work"), None);
    }

    #[test]
    fn help_covers_all_commands_and_env() {
        for needle in [
            "attach",
            "start",
            "list",
            "run",
            "detach",
            "detach-all",
            "status",
            "kill",
            "groups",
            "history",
            "completions",
            "server",
            "client",
            "--ephemeral",
            "mux ls",
            "agent status",
            "agent keep",
        ] {
            assert!(HELP.contains(needle), "help missing {needle}");
        }
        for env in [
            "POSH_DIR",
            "POSH_GROUP",
            "POSH_SESSION",
            "POSH_KEY",
            "POSH_PREDICTION",
            "POSH_SERVER_NETWORK_TMOUT",
            "POSH_SERVER_SIGNAL_TMOUT",
            "POSH_BASE_HISTORY",
        ] {
            assert!(HELP.contains(env), "help missing {env}");
        }
        assert!(HELP.contains("--json"));
        assert!(HELP.contains("-4|-6"));
        assert!(HELP.contains("Ctrl-^"));
        // RFC 0001 namespace forms.
        assert!(HELP.contains("host:[group/]session"));
        assert!(HELP.contains(":[group/]session"));
    }
}
