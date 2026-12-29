//! Roaming remote client (mosh-client/stmclient port): raw-mode tty, a
//! reliable input stream upload, a local terminal model rebuilt from
//! server frames, speculative local echo (predict.rs), and a minimal-diff
//! renderer (display.rs) so frames morph the screen without flicker.

use std::collections::VecDeque;
use std::net::{SocketAddr, ToSocketAddrs};
use std::time::Instant;

use posh_proto::caps::SessionKind;
use posh_term::Terminal;
use poshterity::castx;
use serde_json::{json, Value};

use crate::pty::{self, RawMode};
use crate::remote::caps;
use crate::remote::channel;
use crate::remote::connect_progress::Handoff;
use crate::remote::crypto::Key;
use crate::remote::datagram::{Connection, Family};
use crate::remote::diag;
use crate::remote::display::{self, NotificationEngine, Snapshot};
use crate::remote::framesync::{self, ApplyOutcome, FrameApplier};
use crate::remote::introspect::{self, ClientIntrospection, EchoModel};
use crate::remote::kittykeys::{PaletteKeyNormalizer, ESCAPE_KEY};
use crate::remote::palette::{composite_palette, Palette, PaletteEvent};
use crate::remote::predict::{
    self, PredictionModel, PredictionRenderer, Predictor, RenderStyle,
};
use crate::remote::scrollview::{self, MouseFilter};
use crate::remote::stats::{ClientGauges, FrameKind, PaintSample, PredictSample, Stats};
use crate::remote::sync::{
    self, ClientMessage, FragmentAssembly, Fragmenter, FrameBody, InputOutbox, ScrollbackRing,
    ServerFrame, HEARTBEAT_INTERVAL,
};
use crate::util::{self, now_ms, Error, Result};

const STDIN: i32 = libc::STDIN_FILENO;
const STDOUT: i32 = libc::STDOUT_FILENO;
const SHUTDOWN_GRACE: u64 = 5000; // ms to wait for the shutdown ack

/// Sticky banner raised when the server reports FLAG_WEDGE (the organic wedge
/// watchdog fired, #wedge). Sticky so it survives a fast self-recovery — the
/// user notices even if the stall already passed; dismissed on the next keystroke.
const WEDGE_BANNER: &str = "posh: session stall detected - captured to server log (press any key)";

/// Depth of the client's local scrollback ring (RFC 0002 §3), in rows.
/// Matches the server's default primary ring so a durable local reader can
/// hold roughly what the server syncs; bounds client memory.
const SCROLLBACK_RING_DEPTH: usize = 10_000;

/// The escape-passthrough key: a literal `^` after Ctrl-^ sends one Ctrl-^ to
/// the session (mosh parity). The Ctrl-^ summon key itself is
/// [`crate::remote::kittykeys::ESCAPE_KEY`] (`0x1e`), shared with the local client.
const ESCAPE_PASS_KEY: u8 = b'^';

/// Banner shown only when Ctrl-^ can't open the palette (renderer missing or
/// wedged): the degraded escape prefix, where Ctrl-^ . still quits.
const PALETTE_FALLBACK_HELP: &str =
    "command palette unavailable — \".\" quits, \"^\" gives literal Ctrl-^";

/// The in-flight half of one time-to-paint sample: when the keystroke's bytes
/// were read off stdin, and how long the predictor took over them.
struct PaintPending {
    key_at: Instant,
    predict_us: u64,
}

/// How often the live debug banner's text is rebuilt (and the loop wakes
/// for it). Fast enough to read a changing rtt or paint figure as live,
/// slow enough that the compose it forces is negligible.
const DEBUG_BANNER_REFRESH_MS: u64 = 250;

/// The live debug banner's cached text and the loop-rate sample behind it.
#[derive(Default)]
struct DebugBanner {
    lines: Vec<String>,
    /// When `lines` is next rebuilt (ms).
    next_at: u64,
    /// (loop turns, ms) at the previous rebuild, for the wake-ups/s figure.
    loop_mark: Option<(u64, u64)>,
    loop_hz: u64,
}

/// `POSH_DEBUG_BANNER=1|on|true|yes` starts the client with the banner up.
fn debug_banner_env() -> bool {
    matches!(
        std::env::var("POSH_DEBUG_BANNER").ok().as_deref(),
        Some("1") | Some("on") | Some("true") | Some("yes")
    )
}

/// The banner's segments, freshest values first: transport (srtt / rto /
/// send interval, last-heard age), echo model + render style, prediction
/// gauges, the time-to-paint record, the loop wake rate, and the frame /
/// apply counters. Each is short enough to pack several per row.
fn debug_banner_segments(st: &ClientState, now: u64) -> Vec<String> {
    let ps = st.predict.stats();
    let (correct, _, incorrect) = ps.outcomes;
    let paint = st.stats.paint_snapshot();
    let link = st.stats.link_snapshot();
    let apply = st.stats.apply_snapshot();
    vec![
        format!(
            "posh dbg rtt {:.0}ms rto {}ms iv {}ms heard {}ms",
            st.wire.srtt(),
            st.wire.rto(),
            st.wire.send_interval(),
            now.saturating_sub(st.last_heard)
        ),
        format!(
            "echo {}{}/{}",
            st.predict_model.name(),
            if st.echo_escalation.escalated() { "(auto)" } else { "" },
            st.predict_render.name()
        ),
        format!(
            "pred act={} shown={} ok={} bad={}",
            u8::from(ps.active),
            ps.shown_cells,
            correct,
            incorrect
        ),
        format!(
            "paint {}us avg {}us max {}us n={} unp={}",
            paint.last.total_us,
            paint.avg_us(),
            paint.max_us,
            paint.count,
            paint.unpainted
        ),
        format!("loop {}/s", st.banner.loop_hz),
        format!(
            "rx {} applied {} bh {} late {}",
            link.frames_total, st.applied_num, apply.base_history, link.frame_gaps_late
        ),
    ]
}

/// Packs the segments into at most `max_rows` rows of `cols` columns
/// (greedy, two spaces between segments; a segment wider than a row is
/// truncated by the draw).
fn pack_banner_rows(segments: &[String], cols: usize, max_rows: usize) -> Vec<String> {
    let mut rows: Vec<String> = Vec::new();
    for seg in segments {
        let fits = rows
            .last()
            .is_some_and(|row| row.chars().count() + 2 + seg.chars().count() <= cols);
        if fits {
            let row = rows.last_mut().expect("checked above");
            row.push_str("  ");
            row.push_str(seg);
        } else if rows.len() < max_rows {
            rows.push(seg.clone());
        } else {
            break;
        }
    }
    rows
}

/// Rebuilds the banner text when its refresh is due (the loop-rate figure is
/// the turn delta over the interval), then draws it as reverse-video rows
/// under the connection banner — or from row 0 when that banner is down.
fn apply_debug_banner(st: &mut ClientState, next: &mut Snapshot, now: u64) {
    if now >= st.banner.next_at {
        let turns = st.stats.loop_iters_total();
        if let Some((t0, at)) = st.banner.loop_mark {
            let dt = now.saturating_sub(at).max(1);
            st.banner.loop_hz = turns.saturating_sub(t0) * 1000 / dt;
        }
        st.banner.loop_mark = Some((turns, now));
        st.banner.next_at = now + DEBUG_BANNER_REFRESH_MS;
        let max_rows = if st.rows >= 6 { 2 } else { 1 };
        st.banner.lines =
            pack_banner_rows(&debug_banner_segments(st, now), usize::from(st.cols), max_rows);
    }
    let top_bar = !st.notify.message().is_empty() || st.notify.server_late(now);
    let first = usize::from(top_bar);
    for (i, line) in st.banner.lines.iter().enumerate() {
        display::draw_bar_row(next, first + i, line);
    }
}

/// Rebuild the predictor/renderer for `next` in place and force a clean repaint
/// so stale predicted cells clear; banners the new model. Backs the palette's
/// `echo.set` action.
fn apply_echo_model(st: &mut ClientState, next: PredictionModel, now: u64) {
    st.predict_model = next;
    st.stats.set_gp_active(is_gp_species(next));
    rebuild_prediction(st, &format!("echo: {}", next.name()), now);
}

/// The render-style twin of [`apply_echo_model`] (posh#192): same in-place
/// rebuild, model untouched. Backs the palette's `render.set` action.
fn apply_render_style(st: &mut ClientState, next: RenderStyle, now: u64) {
    st.predict_render = next;
    rebuild_prediction(st, &format!("render: {}", next.name()), now);
}

/// Rebuilds the predictor/renderer pair from `st.predict_model` and
/// `st.predict_render`, forces a clean repaint, and banners `status`.
fn rebuild_prediction(st: &mut ClientState, status: &str, now: u64) {
    let (predict, renderer) =
        predict::build(st.predict_model, st.predict_render, st.predict_overwrite);
    st.predict = predict;
    st.renderer = renderer;
    st.initialized = false;
    // A sticky notice (the wedge-forensics banner, up until a keystroke)
    // outranks this 1 s status line; set_message would clobber it.
    if !st.notify.message_is_sticky() {
        st.notify.set_message(status, false, now);
    }
}

/// Whether a prediction model is one of the evolved GP species (RFC 0007). The
/// metric bus assembles only for these, and their compute timing is collected
/// even with periodic logging off.
fn is_gp_species(model: PredictionModel) -> bool {
    matches!(
        model,
        PredictionModel::Controller | PredictionModel::FromScratch
    )
}

/// Set client-local debug logging to `enabled`: open the default per-pid sink
/// (reusing the SIGUSR2-dump path scheme) or close it, and flip the stats
/// collector so the periodic transport summaries flow while it is on. A no-op
/// (no banner) when already in the requested state.
fn set_logging(st: &mut ClientState, enabled: bool, now: u64) {
    if enabled == util::log_active() {
        return;
    }
    if enabled {
        let path = diag::enable_logging("client");
        st.stats.set_enabled(true);
        st.notify
            .set_message(&format!("debug logging: on ({})", path.display()), false, now);
    } else {
        util::log_disable();
        st.stats.set_enabled(false);
        st.notify.set_message("debug logging: off", false, now);
    }
}

/// A live viewport recording (posh#197): the palette's Start/Stop recording
/// (RFC 0005 `record.set`) tees the client's tty OUTPUT, the user's INPUT
/// keystrokes, and RESIZES into a poshterity `.castx` (RFC 0003) that
/// `poshterity step`/`replay` reconstruct frame-by-frame — the sub-frame
/// cursor-vs-content ordering the deterministic snapshot tests cannot see.
/// `Drop` finalizes the file, so every client-exit path closes it cleanly.
/// Timestamps are seconds since [`start`](Self::start).
struct ViewportRecorder {
    rec: castx::Recorder<std::io::BufWriter<std::fs::File>>,
    start: Instant,
    path: std::path::PathBuf,
}

impl ViewportRecorder {
    /// Open a `.castx` at `path`, sized `rows`x`cols`, tagged with the emulator
    /// revision (golden-frame auditing, like `poshterity record`). `None` if the
    /// file can't be created or the header can't be written — the caller reports
    /// the failure and leaves recording off.
    fn start(path: std::path::PathBuf, rows: u16, cols: u16) -> Option<ViewportRecorder> {
        let file = std::fs::File::create(&path).ok()?;
        let mut rec = castx::Recorder::new(std::io::BufWriter::new(file));
        rec.write_header(&castx::Header {
            version: 2,
            width: cols,
            height: rows,
            poshterity: Some(castx::Poshterity {
                v: 1,
                emu_rev: posh_term::emu_rev(),
            }),
        })
        .ok()?;
        Some(ViewportRecorder {
            rec,
            start: Instant::now(),
            path,
        })
    }

    fn secs(&self) -> f64 {
        self.start.elapsed().as_secs_f64()
    }

    /// Record tty output bytes (`o`) — the composed viewport the client painted.
    fn output(&mut self, bytes: &[u8]) {
        let t = self.secs();
        let _ = self.rec.output(t, bytes);
    }

    /// Record the user's raw keystrokes (`i`); not replayed, but they say which
    /// key caused which frame.
    fn input(&mut self, bytes: &[u8]) {
        let t = self.secs();
        let _ = self.rec.input(t, bytes);
    }

    /// Record a terminal resize (`r`) so replay geometry stays faithful.
    fn resize(&mut self, cols: u16, rows: u16) {
        let t = self.secs();
        let _ = self.rec.resize(t, cols, rows);
    }
}

impl Drop for ViewportRecorder {
    fn drop(&mut self) {
        let _ = self.rec.finish();
    }
}

/// The palette's command list (RFC 0005 §5): the discoverable surface for the
/// escape commands. Ctrl-^ opens this in lieu of a key-prefix menu, so every
/// escape action lives here. The logging entries reflect the current state —
/// client logging from this process, server logging from the last frame's
/// FLAG_SERVER_LOG (`server_log_on`).
fn palette_commands(
    server_log_on: bool,
    scroll_opt: bool,
    debug_banner: bool,
    recording: bool,
    push_offered: bool,
    view: &crate::picker::StackView,
) -> Value {
    // The live debug banner (FDR 0007): a reverse-video line or two under
    // the connection banner with the transport / echo / time-to-paint gauges,
    // refreshed every DEBUG_BANNER_REFRESH_MS while it is up.
    let (banner_name, banner_enabled): (&str, bool) = if debug_banner {
        ("Hide live debug banner", false)
    } else {
        ("Show live debug banner", true)
    };
    // Imperative labels (the verb is the action): "on"/"off" read ambiguously as
    // status, so a user who saw "…: on" assumed it was already enabled.
    let (client_log_name, client_log_enabled): (&str, bool) = if util::log_active() {
        ("Disable client debug logging", false)
    } else {
        ("Enable client debug logging", true)
    };
    let (server_log_name, server_log_enabled): (&str, bool) = if server_log_on {
        ("Disable server debug logging", false)
    } else {
        ("Enable server debug logging", true)
    };
    // posh#100 diagnostic toggle: disabling the scroll-region optimization
    // forces full per-row repaints, avoiding the DECSTBM region scroll that
    // leaves a stuck background on some terminals.
    let (scroll_opt_name, scroll_opt_enabled): (&str, bool) = if scroll_opt {
        ("Disable scroll-region optimization", false)
    } else {
        ("Enable scroll-region optimization", true)
    };
    // Viewport recording (posh#197): tee the live viewport to a `.castx` for
    // frame-by-frame replay. Imperative label like the toggles above.
    let (record_name, record_enabled): (&str, bool) = if recording {
        ("Stop recording", false)
    } else {
        ("Start recording", true)
    };
    // Stacked switching: *Back* pops the session this viewport switched
    // away from (kept running) — the FIRST row while there is one (design
    // 2026-09-21 §3: Ctrl-^ Enter is "go back"), then the picker.
    let mut commands: Vec<Value> = super::palette_view::back_row(view).into_iter().collect();
    commands.extend([
        // FDR 0016: the palette as picker — list the reachable sessions and
        // switch this viewport to one (the client ends with a switch outcome
        // and the front door re-attaches).
        json!({ "name": "Switch session…", "action": { "method": "session.list" } }),
        json!({ "name": "Echo: adaptive", "action": { "method": "echo.set", "params": { "model": "adaptive" } } }),
        json!({ "name": "Echo: optimistic", "action": { "method": "echo.set", "params": { "model": "optimistic" } } }),
        json!({ "name": "Echo: always", "action": { "method": "echo.set", "params": { "model": "always" } } }),
        json!({ "name": "Echo: never", "action": { "method": "echo.set", "params": { "model": "never" } } }),
        // RFC 0007 evolved-predictor pilot: select `controller` to turn the GP
        // predictor on (it falls back to the adaptive shadow until it earns the
        // display, §7.1); pick any other Echo entry to turn it back off.
        json!({ "name": "Echo: controller (evolved GP)", "action": { "method": "echo.set", "params": { "model": "controller" } } }),
        json!({ "name": "Echo: from-scratch (evolved GP)", "action": { "method": "echo.set", "params": { "model": "scratch" } } }),
        // posh#192: the prediction render style, independent of the model.
        json!({ "name": "Render: lookalike", "action": { "method": "render.set", "params": { "style": "lookalike" } } }),
        json!({ "name": "Render: underline", "action": { "method": "render.set", "params": { "style": "replace" } } }),
        json!({ "name": "Render: dim", "action": { "method": "render.set", "params": { "style": "dim" } } }),
        json!({ "name": client_log_name, "action": { "method": "logging.set", "params": { "enabled": client_log_enabled } } }),
        json!({ "name": server_log_name, "action": { "method": "logging.set", "params": { "scope": "server", "enabled": server_log_enabled } } }),
        json!({ "name": scroll_opt_name, "action": { "method": "render.scroll_opt", "params": { "enabled": scroll_opt_enabled } } }),
        json!({ "name": banner_name, "action": { "method": "debug.banner", "params": { "enabled": banner_enabled } } }),
        json!({ "name": record_name, "action": { "method": "record.set", "params": { "enabled": record_enabled } } }),
        // RFC 0016 §5: push-cmd when the daemon offered it (M2 only), else
        // the FDR 0008 overlay — never both.
        if push_offered {
            json!({ "name": "Push shell", "action": { "method": "shell.push" } })
        } else {
            json!({ "name": "Shell out (server)", "action": { "method": "shell.open" } })
        },
        json!({ "name": "Reset & resync (force redraw)", "action": { "method": "session.resync" } }),
        json!({ "name": "Dump wedge forensics", "action": { "method": "session.forensics" } }),
        json!({ "name": "Show wedge debug info", "action": { "method": "session.debuginfo" } }),
        // #false-disconnect: the transport-liveness view — why the "Last contact"
        // banner fired (frame-arrival gaps, heartbeats, retransmits, srtt/rto),
        // distinct from the apply-stall wedge view above.
        json!({ "name": "Show connection health", "action": { "method": "session.linkinfo" } }),
        // RFC 0007: the local-echo prediction state — outcome gauges for every
        // model, plus the live evolution-loop stats (generations, champion,
        // hyphence champion record) when a GP species is selected.
        json!({ "name": "Show echo prediction stats", "action": { "method": "session.predictinfo" } }),
        json!({ "name": "Show agent-forwarding debug info", "action": { "method": "session.agentinfo" } }),
        // M2 design revision (2026-08-05): the env-var verification surface —
        // version, connection mode, and every transport gate's RESOLVED value
        // with its source, so "is POSH_X actually affecting this session?"
        // is answerable in-session.
        json!({ "name": "About / transport info", "action": { "method": "session.aboutinfo" } }),
        json!({ "name": "Suspend client", "action": { "method": "client.suspend" } }),
        json!({ "name": "Quit session", "action": { "method": "app.quit" } }),
    ]);
    Value::Array(commands)
}

/// The palette's heading (RFC 0005 `ui.show` `title`): the live link latency
/// and the echo model in effect, so "how bad is this link and what is posh
/// doing about it" costs zero keystrokes beyond opening the palette. SRTT is
/// the wire's estimator (the same number "Show connection health" dumps,
/// with the RTO and the rest); the echo label names an automatic slow-link
/// switch as such. Kept under ~40 columns: posh-palette's panel is a fixed
/// 46 columns with 2-column padding and word-wraps a longer heading.
fn palette_title(srtt_ms: f64, model: PredictionModel, auto_escalated: bool) -> String {
    let auto = if auto_escalated { " (auto)" } else { "" };
    format!("rtt {srtt_ms:.0}ms · echo: {}{auto}", model.name())
}

/// What `open_palette` hands the renderer as the heading: the rtt / echo
/// line with the session stack's predecessor appended by `palette_view`
/// (`… · back: <top> [+N]`, abbreviated to the renderer's budget).
fn palette_heading(
    view: &crate::picker::StackView,
    srtt_ms: f64,
    model: PredictionModel,
    auto_escalated: bool,
) -> String {
    super::palette_view::commands_title(view, Some(&palette_title(srtt_ms, model, auto_escalated)))
}

/// Summon the command palette: spawn the renderer on first use, then show it.
/// Returns whether it opened (false if the renderer can't be spawned, leaving
/// the caller to fall back to the emergency-quit prefix).
fn open_palette(st: &mut ClientState) -> bool {
    let view = crate::picker::stack_view();
    let commands = palette_commands(
        st.server_log_on,
        st.scroll_opt,
        st.debug_banner,
        st.record.is_some(),
        st.push_offered,
        &view,
    );
    let title = palette_heading(&view, st.wire.srtt(), st.predict_model, st.echo_escalation.escalated());
    let Some(p) = Palette::summon(&mut st.palette, st.rows, st.cols) else {
        return false;
    };
    p.open(&title, commands);
    st.initialized = false; // repaint to show the overlay
    true
}

/// Wall-clock milliseconds since the epoch (the `CLIENT_IDENT` start anchor;
/// `now_ms` is monotonic and unsuitable for a cross-host identity).
fn unix_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The §2.2 wire ordinal of a prediction model.
fn echo_model_wire(model: PredictionModel) -> EchoModel {
    match model {
        PredictionModel::Adaptive => EchoModel::Adaptive,
        PredictionModel::Always => EchoModel::Always,
        PredictionModel::Never => EchoModel::Never,
        PredictionModel::Experimental => EchoModel::Experimental,
        PredictionModel::Optimistic => EchoModel::Optimistic,
        PredictionModel::Controller => EchoModel::Controller,
        PredictionModel::FromScratch => EchoModel::Scratch,
    }
}

/// This client's identity (RFC 0014 §1): the same shape the server reports.
fn client_ident(st: &ClientState) -> introspect::Ident {
    introspect::Ident {
        version: env!("POSH_VERSION").into(),
        git_sha: env!("POSH_GIT_SHA").into(),
        pid: std::process::id(),
        start_unix_ms: st.start_unix_ms,
    }
}

/// THE client introspection value (RFC 0014 §2/§7), built from live state.
/// Every reporting surface — the wire entry, the SIGUSR2 dump, the palette's
/// echo stats — renders from this, never from the fields directly.
fn client_introspection(st: &ClientState) -> ClientIntrospection {
    let ps = st.predict.stats();
    let (correct, nocredit, incorrect) = ps.outcomes;
    let gate_on = predict::escalation_selected();
    let governing = st.echo_escalation.governing();
    let srtt = st.wire.srtt();
    let clamp32 = |v: u64| v.min(u32::MAX as u64) as u32;
    ClientIntrospection {
        echo_model: echo_model_wire(st.predict_model),
        control: introspect::EchoControl {
            governing,
            escalated: governing && st.echo_escalation.escalated(),
            gate_off: !gate_on,
            // With the gate on, "not governing and not the palette" is the
            // env pin (`client_env_config`); with it off the machine never
            // governs, so an env pin is unknowable and reads as gate-off.
            pinned_env: gate_on && !governing && !st.echo_pinned_palette,
            pinned_palette: !governing && st.echo_pinned_palette,
        },
        gates: introspect::Gates {
            echo_on: st.echo_on,
            alt_screen: st.server_term.is_alt_screen(),
            predict_active: ps.active,
        },
        codec: introspect::Codec::from_label(st.framesync.label()),
        // The estimator's pre-sample placeholder is not a measurement
        // (FDR 0006: the escalation machine ignores it for the same reason).
        srtt_ms: st.wire.srtt_measured().then(|| srtt.round() as u32),
        rto_ms: clamp32(st.wire.rto()),
        thresholds: introspect::Thresholds {
            escalate_srtt_ms: predict::ESCALATE_SRTT_MS as u16,
            escalate_hold_ms: predict::ESCALATE_HOLD_MS as u16,
            deescalate_srtt_ms: predict::DEESCALATE_SRTT_MS as u16,
            deescalate_hold_ms: predict::DEESCALATE_HOLD_MS as u16,
        },
        outcomes: introspect::Outcomes {
            correct: clamp32(correct),
            nocredit: clamp32(nocredit),
            incorrect: clamp32(incorrect),
            mispredict_resets: clamp32(ps.mispredict_resets),
        },
    }
}

/// This client's own §4.2 record, as the dump and palette print it.
fn client_record(st: &ClientState) -> introspect::ClientRecord {
    introspect::ClientRecord {
        ident: Some(client_ident(st)),
        state: Some(client_introspection(st)),
        age_ms: Some(0),
        via_relay_pid: None,
    }
}

/// RFC 0014 §1.2: re-attach `CLIENT_IDENT` at this cadence after the first
/// message, so a lossy first message still converges.
const IDENT_RESEND_MS: u64 = 30_000;
/// RFC 0014 §2.5: the `CLIENT_STATE` heartbeat, and the floor between sends.
const STATE_HEARTBEAT_MS: u64 = 5_000;
const STATE_MIN_INTERVAL_MS: u64 = 1_000;

/// The RFC 0014 unsolicited entries for this message: identity on the first
/// message, after a resync, and every [`IDENT_RESEND_MS`]; state on the first
/// message, after a resync, on any non-counter change (rate-floored), and at
/// the heartbeat. Counters alone never trigger a send (§2.5).
fn client_introspection_caps(st: &mut ClientState, now: u64, resync: bool) -> Vec<caps::Cap> {
    let mut out = Vec::with_capacity(2);
    if resync || st.ident_sent_at == 0 || now.saturating_sub(st.ident_sent_at) >= IDENT_RESEND_MS {
        out.push(introspect::encode_client_ident(&client_ident(st)));
        st.ident_sent_at = now.max(1);
    }
    let cur = client_introspection(st);
    let send = match st.state_sent {
        None => true,
        Some(_) if resync => true,
        Some((prev, at)) => {
            let since = now.saturating_sub(at);
            let changed = ClientIntrospection {
                outcomes: prev.outcomes,
                ..cur
            } != prev;
            since >= STATE_HEARTBEAT_MS || (changed && since >= STATE_MIN_INTERVAL_MS)
        }
    };
    if send {
        out.push(introspect::encode_client_state(&cur));
        st.state_sent = Some((cur, now));
    }
    out
}

/// Write the full client transport snapshot — and a byte-level forensic bundle
/// if an apply-stall is pending — to the diagnostic sink. Shared by the SIGUSR2
/// handler and the "Show wedge debug info" palette command (#3), so both record
/// the identical forensic state on disk.
fn dump_client_state(st: &ClientState, now: u64) {
    let ps = predict_sample(&st.predict.stats());
    diag::ClientState {
        client: client_record(st),
        remote: st.wire.remote(),
        last_send_age_ms: (st.last_send != 0).then(|| now.saturating_sub(st.last_send)),
        last_heard_age_ms: now.saturating_sub(st.last_heard),
        applied_num: st.applied_num,
        outbox_base: st.outbox.base(),
        outbox_pending: st.outbox.pending().len(),
        scrollback_len: st.scrollback.len(),
        srtt: st.wire.srtt(),
        rto: st.wire.rto(),
        send_interval: st.wire.send_interval(),
        bytes_rx: st.wire.bytes_rx(),
        bytes_tx: st.wire.bytes_tx(),
        predict_active: ps.active,
        predict_shown: ps.shown,
        predict_epoch_lag: ps.epoch_lag,
        term_gen: st.server_term.generation(),
        rows: st.rows,
        cols: st.cols,
        echo_on: st.echo_on,
        codec: st.framesync.label(),
        title: st.server_term.title().to_string(),
        apply: st.stats.apply_snapshot(),
        paint: st.stats.paint_snapshot(),
        link: st.stats.link_snapshot(),
        server_late: st.notify.server_late(now),
        server_diag: st.last_server_diag,
    }
    .dump();
    if let Some(reack) = st.last_reack.as_ref() {
        let _ = diag::capture_forensics(st.applied_num, &st.applied_data, reack);
    }
}

/// The compact on-screen wedge-triage line for the "Show wedge debug info"
/// palette command (#3): the handful of fields that distinguish a wedge's cause,
/// readable without a second terminal because the notify banner composites even
/// while the session content is frozen (the client loop, palette, and renderer
/// all keep running — only the apply path is stuck). `reack=yes` is the
/// apply-stall signal; `srv=` shows the far side when the client is in a debug
/// posture so the server piggyback (CAP_DIAG, #6) was negotiated, else `off`.
fn wedge_debug_summary(st: &ClientState, now: u64) -> String {
    let srv = match st.last_server_diag {
        Some(d) => format!(
            "(pid={} num={} acked={} out={} pty={})",
            d.pid, d.current_num, d.acked_num, d.outstanding, d.pty_open as u8
        ),
        None => "off".to_string(),
    };
    format!(
        "debug: pid={} applied={} heard={}ms gen={} reack={} srv={}",
        std::process::id(),
        st.applied_num,
        now.saturating_sub(st.last_heard),
        st.server_term.generation(),
        if st.last_reack.is_some() { "yes" } else { "no" },
        srv,
    )
}

/// The connection-health summary for the "Connection health" palette command
/// (#false-disconnect): the transport-LIVENESS fields, distinct from the
/// apply-stall wedge view above. It answers "why did posh think the server
/// disconnected?" — the banner (`late=`) keys purely on the gap since the last
/// decoded frame (`heard=`) crossing `SERVER_LATE_AFTER`, NOT on measured loss.
/// So a large `gap_max` / nonzero `late_gaps` on a link with healthy
/// `retransmits` and steady `heartbeats` (Empty frames, the RFC 0008 §3
/// keepalive) is the false-disconnect fingerprint: the banner tripped on a
/// lost/late heartbeat while the session was alive underneath. `srtt`/`rto`
/// contextualize the pacing; `send_iv` is the client's own send cadence.
/// Composites over a frozen session like the wedge view — readable in-session
/// without a second terminal or knowing the pid.
/// The palette About / transport-info table (M2 design revision,
/// user-requested): posh version + git sha, the live connection mode, and
/// every transport gate's RESOLVED value with its source (`env=...` vs
/// `default`) — the surface that answers "is this env var actually
/// affecting behavior?" without reading code. Gate resolution goes through
/// the same selectors the gates themselves use, so this table can never
/// drift from the behavior it reports. Live congestion numbers stay on the
/// mux `MuxStatus` line (`just debug-posh-dump`) — surfacing them here is a
/// recorded follow-up, not a v1 row.
/// RFC 0013 §2 tuning lever: how long the About command keeps requesting
/// on-demand server state. 10 s covers several frame round-trips on any
/// usable link while bounding the per-frame overhead; revisit if state
/// blocks visibly inflate frames on slow links (the design doc's change
/// signal).
const STATE_REQUEST_WINDOW_MS: u64 = 10_000;

/// posh#168: the About line that makes an M2 mismatch explicit — the gates
/// asked for a mux session channel (`requested`) but this connection is a
/// per-invocation one — with the recorded fallback reason, or the note that
/// this invocation never tried. `None` when there is no mismatch.
fn mux_sessions_mismatch(requested: bool, st: &ClientState) -> Option<String> {
    if !requested || matches!(st.wire, Wire::Mux(_)) {
        return None;
    }
    let reason = st.mux_fallback.as_deref().unwrap_or("not attempted by this invocation");
    Some(format!("mux sessions: requested but riding UDP ({reason})"))
}

fn about_summary(st: &ClientState) -> String {
    let gate = |name: &str, resolved: bool| {
        let src = match std::env::var(name) {
            Ok(v) => format!("env={v:?}"),
            Err(_) => "default".to_string(),
        };
        format!("{name}={} ({src})", if resolved { "on" } else { "off" })
    };
    let mode = match &st.wire {
        Wire::Udp(_) if st.enveloped => "per-invocation connection (enveloped)",
        Wire::Udp(_) => "per-invocation connection (baseline)",
        Wire::Mux(_) => "mux session channel (shared connection)",
    };
    // M2 rides only when both gates are on (`cmd_ssh_session`).
    let mux_sessions_requested =
        crate::remote::mux::mux_selected() && crate::remote::mux::mux_sessions_selected();
    let mode = match mux_sessions_mismatch(mux_sessions_requested, st) {
        Some(mismatch) => format!("{mode}\n{mismatch}"),
        None => mode.to_string(),
    };
    // POSH_RELAY's parser lives in main.rs (`relay_enabled`; only "0"
    // disables — posh#154 tracks the cross-gate normalization).
    let relay_on = std::env::var("POSH_RELAY").as_deref() != Ok("0");
    // RFC 0013: the far end's identity + the cached state report with its
    // age. `unknown` covers both a pre-RFC-0013 server and a not-yet-
    // delivered ident (the request is still riding our messages).
    let remote = match &st.server_ident {
        Some(id) => {
            let now_wall = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            format!(
                "remote: posh {} pid={} up={}s",
                id.build(),
                id.pid,
                now_wall.saturating_sub(id.start_unix_ms) / 1000,
            )
        }
        None => "remote: unknown (pre-RFC-0013 server, or not yet delivered)".to_string(),
    };
    let remote_state = match &st.last_server_diag {
        Some(d) => format!(
            "remote state: frames {}..{} outstanding={} pty_open={} (as of {}s ago)",
            d.acked_num,
            d.current_num,
            d.outstanding,
            d.pty_open,
            now_ms().saturating_sub(st.last_server_diag_at) / 1000,
        ),
        None => "remote state: (requested; reopen About to refresh)".to_string(),
    };
    // RFC 0013 §5.2 (#193): what the session is running, as the daemon
    // last reported it on a frame — the same label `posh list` shows.
    let activity = match &st.session_activity {
        Some(a) if !a.label().is_empty() => format!("activity: {}", a.label()),
        Some(_) => "activity: unknown".to_string(),
        None => "activity: (not reported; pre-#193 daemon, or not yet delivered)".to_string(),
    };
    format!(
        "posh {}\n{remote}\n{remote_state}\n{activity}\nmode: {mode}\n{}\n{}\n{}\n{}\n{}\n{}",
        env!("POSH_BUILD"),
        gate("POSH_MUX", crate::remote::mux::mux_selected()),
        gate("POSH_MUX_SESSIONS", crate::remote::mux::mux_sessions_selected()),
        // Effective only on a mux session channel: the relay does not
        // forward CAP_PACED (ADR 0007).
        gate("POSH_PACED", st.paced && matches!(st.wire, Wire::Mux(_))),
        gate("POSH_CHANNELS", crate::remote::sshwrap::channels_selected()),
        gate("POSH_CONGESTION", crate::remote::agent::congestion_selected()),
        gate("POSH_RELAY", relay_on),
    )
}

fn link_debug_summary(st: &ClientState, now: u64) -> String {
    let l = st.stats.link_snapshot();
    let heard = now.saturating_sub(st.last_heard);
    let late = st.notify.server_late(now);
    format!(
        "link: pid={} remote={} heard={heard}ms late={} (banner>{}ms)\n\
         rx: total={} full={} diff={} heartbeats={} scrollback={} retransmits={}\n\
         gaps: max={}ms late_gaps={} srtt={:.0}ms rto={}ms send_iv={}ms",
        std::process::id(),
        st.wire
            .remote()
            .map_or_else(|| "mux-ipc".to_string(), |a| a.to_string()),
        if late { "yes" } else { "no" },
        display::SERVER_LATE_AFTER,
        l.frames_total,
        l.frames_full,
        l.frames_diff,
        l.heartbeats_rx,
        l.frames_scrollback,
        l.retransmits,
        l.frame_gap_ms_max,
        l.frame_gaps_late,
        st.wire.srtt(),
        st.wire.rto(),
        st.wire.send_interval(),
    )
}

/// Two-line SSH agent-forwarding diagnostic (FDR 0004). The client line: whether
/// forwarding is configured + the local agent socket, whether the peer advertised
/// `CAP_AGENT_FORWARD` (the "is the server forwarding at all?" signal — `no` here
/// is the most common misconfig), the live forwarded-channel count, and the agent
/// byte-stream offsets (`out_base` / unacked `pending` / `in_ack`; a growing
/// `pending` with a stuck `in_ack` means the peer is not consuming the stream).
/// The server line: the remote `AgentEndpoint`'s own channel count, next
/// channel id, and well-known-symlink health, forwarded over `CAP_DIAG`. Backs the
/// palette `session.agentinfo` action.
fn agent_debug_summary(st: &ClientState) -> String {
    let Some(agent) = st.agent.as_ref() else {
        return "agent-fwd: off (no local SSH agent, or disabled by policy)".to_string();
    };
    let client = format!(
        "agent-fwd: on sock={} peer-advertised={} channels={} out_base={} pending={}B in_ack={}\n\
         stream: sent={}B queued={}B resent={}B ({})",
        agent.source().display(),
        if st.agent_seen { "yes" } else { "no" },
        agent.live_channel_count(),
        st.agent_stream.send_base(),
        st.agent_stream.pending().len(),
        st.agent_stream.recv_ack(),
        st.agent_stream.sent_bytes(),
        st.agent_stream.queued_bytes(),
        st.agent_stream.resent_bytes(),
        // The posh#142 headline: what fraction of agent bytes on the wire were
        // re-sends of an unacked tail. 0% means cumulative-only ack has cost
        // nothing on this connection.
        match st.agent_stream.sent_bytes() {
            0 => "0%".to_string(),
            sent => format!(
                "{:.0}% resent",
                100.0 * st.agent_stream.resent_bytes() as f64 / sent as f64
            ),
        },
    );
    // The server endpoint's own state, forwarded over CAP_DIAG (FDR 0004).
    // Absent until the first diag frame arrives; `agent: None` means the
    // server is not forwarding (or predates this extension).
    let server = match st.last_server_diag.and_then(|d| d.agent) {
        Some(a) => format!(
            "server: endpoint=up channels={} next_chan={} symlink={} \
             sent={}B queued={}B resent={}B",
            a.live_channels,
            a.next_channel_id,
            if a.symlink_ok { "ok" } else { "broken" },
            a.bytes_sent,
            a.bytes_queued,
            a.resent(),
        ),
        None if st.last_server_diag.is_some() => {
            "server: endpoint=down (no server-side forwarding, or an older server)".to_string()
        }
        None => "server: (state not yet received)".to_string(),
    };
    format!("{client}\n{server}")
}

/// The local-echo prediction summary for the "Show echo prediction stats"
/// palette command (RFC 0007): the selected model and which predictor is
/// actually displayed, the outcome gauges every model reports, and — when an
/// evolved GP species is running — the evolution-loop state: generations
/// stepped, population/window sizes, the champion's rank/size and its §7.1
/// standing vs the adaptive shadow, and the champion hyphence-doc record under
/// `$XDG_DATA_HOME` (§8).
fn predict_debug_summary(st: &ClientState) -> String {
    let ps = st.predict.stats();
    // RFC 0014 §7: the first line IS the §4.2 client line — what a serving
    // side's `posh status` prints for this client — and the human-readable
    // lines below read from the same struct, so the two cannot disagree.
    let ci = client_introspection(st);
    let mut out = format!(
        "{}\necho model: {}{}\nrender: show={} style={} (the model advises; the renderer decides) \
         last paint: painted={} marked={} held={} cursor={} step_skipped={}\n\
         time-to-paint (keystroke read → tty write, this process): {}\n\
         slow-link escalation: {} (srtt {:.0}ms; escalate >{}ms held {}s, recover <{}ms held {}s)\n\
         outcomes: correct={} nocredit={} incorrect={} \
         resets={} epoch_lag={} advised_cells={} srtt_trigger={}",
        introspect::render_client_line(&client_record(st)),
        ci.echo_model.name(),
        if ci.control.escalated { " (auto: slow link)" } else { "" },
        predict::ShowPolicy::from_env().name(),
        st.predict_render.name(),
        st.last_render.painted_cells,
        st.last_render.marked_cells,
        st.last_render.held_cells,
        st.last_render.cursor_painted as u8,
        st.last_render.step_skipped as u8,
        st.stats.paint_snapshot().format(),
        match (ci.control.governing, ci.control.escalated) {
            (false, _) => "off (model pinned, or POSH_ECHO_ESCALATE=0)",
            (true, false) => "armed (adaptive)",
            (true, true) => "escalated (optimistic)",
        },
        st.wire.srtt(),
        ci.thresholds.escalate_srtt_ms,
        ci.thresholds.escalate_hold_ms / 1000,
        ci.thresholds.deescalate_srtt_ms,
        ci.thresholds.deescalate_hold_ms / 1000,
        ci.outcomes.correct,
        ci.outcomes.nocredit,
        ci.outcomes.incorrect,
        ci.outcomes.mispredict_resets,
        ps.epoch_lag,
        ps.shown_cells,
        if ps.srtt_trigger { "on" } else { "off" },
    );
    match st.predict.evolution() {
        Some(ev) => {
            out.push_str(&format!(
                "\nevolution: gen={} pop={} window={} displayed={} streak={:+}\
                 \nchampion: rank={} size={} nodes, saves={}",
                ev.generations,
                ev.population,
                ev.window,
                if ev.champion_displayed {
                    "champion (GP)"
                } else {
                    "shadow (adaptive floor)"
                },
                ev.champion_streak,
                ev.champion_rank,
                ev.champion_size,
                ev.champion_saves,
            ));
            match ev.last_champion_doc {
                Some(p) => out.push_str(&format!("\nchampion doc: {}", p.display())),
                None => out.push_str("\nchampion doc: (none written yet)"),
            }
        }
        None => out.push_str("\nevolution: inactive (select an evolved GP echo model)"),
    }
    out
}

/// Present a debug-info summary (#99): in a copyable, dismissable palette dialog
/// when the renderer is available, else the notification banner as a fallback so
/// the command never silently no-ops. Either surface composites over the session,
/// so it stays readable even while the session is frozen.
fn show_debug_info(st: &mut ClientState, title: &str, body: &str, now: u64) {
    if let Some(p) = st.palette.as_mut() {
        p.show_dialog(title, body);
    } else {
        st.notify.set_message(body, false, now);
    }
}

/// The recording notice's title: `event` ("started" / "saved") on `host`.
fn recording_title(event: &str, host: &str) -> String {
    format!("recording {event} on {host}")
}

/// Present a recording's path (FDR 0018) in the copyable, dismissable
/// About-style dialog (#99 `show_dialog` + OSC 52 *Copy*), not a fleeting
/// banner. The file is in THIS process's sink dir, so on the client's host —
/// not necessarily the session's (posh#256) — and the title names it. The
/// body is the BARE path so *Copy* yields exactly it; the banner fallback,
/// having no title, carries both. Also written to the debug log.
fn show_recording_path(st: &mut ClientState, event: &str, path: &std::path::Path, now: u64) {
    let host = diag::client_hostname();
    let title = recording_title(event, &host);
    util::log_write("record", &format!("{event} host={host} path={}", path.display()));
    if let Some(p) = st.palette.as_mut() {
        p.show_dialog(&title, &path.display().to_string());
    } else {
        st.notify.set_message(&format!("{title}: {}", path.display()), false, now);
    }
}

/// RFC 0016 §5: how long a push-cmd request waits for its re-home.
const PUSH_ANSWER_MS: u64 = 10_000;

/// The notice while a shell request (push or overlay) awaits its answer;
/// whatever answers it clears the notice only if it still reads this.
const OPENING_SHELL: &str = "opening shell\u{2026}";

/// The push-cmd request this message carries (RFC 0016 §3), if one is
/// pending; past its deadline the request is dropped and the user told.
fn push_request_cap(st: &mut ClientState, now: u64) -> Option<caps::Cap> {
    let (token, deadline) = st.pending_push?;
    if now > deadline {
        st.pending_push = None;
        st.notify.set_message("push shell: no answer from the session", false, now);
        return None;
    }
    Some(caps::encode_push_cmd_request(token))
}

/// A re-home landed (FDR 0012 / RFC 0016 §4.3): any push request is
/// answered, and the offer belongs to the session we left.
fn note_rehome(st: &mut ClientState, now: u64) {
    st.push_offered = false;
    if st.pending_push.take().is_some() && st.notify.message() == OPENING_SHELL {
        st.notify.set_message("", false, now);
    }
}

/// Dispatch a palette-selected command action (RFC 0005 §7). Returns whether the
/// client should send to the server promptly (the escape-to-shell flag or quit).
fn dispatch_palette_action(
    st: &mut ClientState,
    raw: &RawMode,
    method: &str,
    params: &Value,
    now: u64,
) -> bool {
    match method {
        "echo.set" => {
            if let Some(model) = params
                .get("model")
                .and_then(Value::as_str)
                .and_then(|m| PredictionModel::parse(Some(m)).ok())
            {
                // An explicit choice pins the model; choosing adaptive hands
                // the slow-link escalation back its governance (un-escalated,
                // so it re-evaluates from the live SRTT).
                st.echo_escalation
                    .on_explicit(model, predict::escalation_selected());
                // RFC 0014 §2.3: `adaptive` re-arms governance (not a pin);
                // anything else is a palette pin, reported as such.
                st.echo_pinned_palette = model != PredictionModel::Adaptive;
                apply_echo_model(st, model, now);
            }
            false
        }
        "render.set" => {
            if let Some(style) = params
                .get("style")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .and_then(|s| RenderStyle::parse(Some(s)).ok())
            {
                apply_render_style(st, style, now);
            }
            false
        }
        "logging.set" => {
            let enabled = params.get("enabled").and_then(Value::as_bool);
            if params.get("scope").and_then(Value::as_str) == Some("server") {
                // Server-side toggle (#3): request the state change over the wire;
                // the server applies it and reports back via FLAG_SERVER_LOG.
                if let Some(en) = enabled {
                    st.flags |= if en {
                        sync::CLIENT_FLAG_LOG_ON
                    } else {
                        sync::CLIENT_FLAG_LOG_OFF
                    };
                    let msg = if en {
                        "server debug logging: on (requested)"
                    } else {
                        "server debug logging: off (requested)"
                    };
                    st.notify.set_message(msg, false, now);
                }
                return true; // send the request flag promptly
            }
            if let Some(en) = enabled {
                set_logging(st, en, now); // client-local (default scope)
            }
            false
        }
        "debug.banner" => {
            // FDR 0007: the live debug banner. Client-local; a full repaint
            // so the rows it covered (or uncovers) redraw at once.
            if let Some(en) = params.get("enabled").and_then(Value::as_bool) {
                st.debug_banner = en;
                st.banner = DebugBanner::default();
                st.initialized = false;
                st.notify.set_message(
                    if en { "debug banner: on" } else { "debug banner: off" },
                    false,
                    now,
                );
            }
            false
        }
        "render.scroll_opt" => {
            // posh#100 diagnostic: flip new_frame's scroll-shortcut optimization
            // and force a full repaint so the new mode takes effect immediately.
            if let Some(en) = params.get("enabled").and_then(Value::as_bool) {
                st.scroll_opt = en;
                st.initialized = false;
                st.notify.set_message(
                    if en {
                        "scroll-region optimization: on"
                    } else {
                        "scroll-region optimization: off"
                    },
                    false,
                    now,
                );
            }
            false
        }
        "record.set" => {
            // Viewport recording (posh#197): start tees the client's output /
            // input / resize into a `.castx`; stop drops the recorder, whose
            // `Drop` finalizes the file. Client-local — no wire send.
            let enabled = params
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if enabled {
                if st.record.is_none() {
                    let path = diag::record_path();
                    match ViewportRecorder::start(path.clone(), st.rows, st.cols) {
                        Some(rec) => {
                            st.record = Some(rec);
                            show_recording_path(st, "started", &path, now);
                        }
                        None => st.notify.set_message(
                            &format!("recording: could not open {}", path.display()),
                            false,
                            now,
                        ),
                    }
                }
            } else if let Some(rec) = st.record.take() {
                let path = rec.path.clone();
                drop(rec); // Drop finalizes the .castx (flush held UTF-8 + writer)
                show_recording_path(st, "saved", &path, now);
            }
            false
        }
        "shell.open" => {
            // FDR 0008 escape-to-shell: a one-shot sticky flag the next message
            // carries; the server spawns the overlay shell in the session cwd.
            st.flags |= sync::CLIENT_FLAG_ESCAPE;
            st.notify.set_message(OPENING_SHELL, true, now);
            true
        }
        "shell.push" => {
            // RFC 0016 §3: a fresh token that rides every message until the
            // re-home lands (`note_rehome`) or PUSH_ANSWER_MS passes.
            st.pending_push = Some((crate::remote::crypto::random_token(), now + PUSH_ANSWER_MS));
            st.notify.set_message(OPENING_SHELL, true, now);
            true
        }
        "session.resync" => {
            // Force the server to send a Full keyframe (#wedge): the client is
            // wedged rejecting diffs against a base it isn't at and the automatic
            // stale-ack -> Full recovery didn't fire. One-shot flag like
            // CLIENT_FLAG_ESCAPE; the server drops its acked baseline so the next
            // frame is a Full this client applies unconditionally.
            st.flags |= sync::CLIENT_FLAG_RESYNC;
            st.notify.set_message("resyncing\u{2026}", true, now);
            true
        }
        "session.forensics" => {
            // Write a byte-level apply-stall forensic bundle on demand (#90/#94).
            // Only meaningful while wedged (a reack is pending); otherwise says so.
            let msg = match st.last_reack.as_ref() {
                Some(reack) => {
                    match diag::capture_forensics(st.applied_num, &st.applied_data, reack) {
                        Some(path) => format!("wedge forensics: {}", path.display()),
                        None => "wedge forensics: write failed".to_string(),
                    }
                }
                None => "wedge forensics: nothing pending (not wedged)".to_string(),
            };
            st.notify.set_message(&msg, false, now);
            false
        }
        "session.debuginfo" => {
            // Show the wedge-triage info (visible even while frozen) and write the
            // full transport snapshot to the diagnostic sink (#3), so the user can
            // read the cause in-session and keep the forensic record without a
            // second terminal or knowing the pid.
            let summary = wedge_debug_summary(st, now);
            dump_client_state(st, now);
            show_debug_info(st, "wedge debug", &summary, now);
            false
        }
        "session.linkinfo" => {
            // #false-disconnect: show the transport-liveness view (why the "Last
            // contact" banner fired) and mirror the full snapshot to the sink —
            // same pattern as session.debuginfo, but the liveness class rather
            // than the apply-stall class. Readable while frozen; no wire send.
            let summary = link_debug_summary(st, now);
            dump_client_state(st, now);
            show_debug_info(st, "connection health", &summary, now);
            false
        }
        "session.predictinfo" => {
            // RFC 0007: show the local-echo prediction state (model, outcome
            // gauges, evolution-loop stats + champion record) and log it, so
            // the evolved predictor can be inspected from the palette
            // in-session, without a debug sink or a second terminal.
            let summary = predict_debug_summary(st);
            util::log_write("predictinfo", &summary);
            show_debug_info(st, "echo prediction", &summary, now);
            false
        }
        "session.agentinfo" => {
            // FDR 0004: show the client-side agent-forwarding state and log it, so
            // forwarding can be diagnosed from the palette in-session.
            let summary = agent_debug_summary(st);
            util::log_write("agentinfo", &summary);
            show_debug_info(st, "agent forwarding", &summary, now);
            false
        }
        "session.aboutinfo" => {
            // M2: version + connection mode + every gate's resolved value
            // and source — the "which env vars are live?" table.
            // RFC 0013 §2: arm the bounded state-request window FIRST, and
            // ask to send promptly so the request goes out — the dialog
            // shows the cached remote report with its age; reopening About
            // refreshes with what the window fetched.
            st.state_request_until = now + STATE_REQUEST_WINDOW_MS;
            let summary = about_summary(st);
            util::log_write("aboutinfo", &summary);
            show_debug_info(st, "about / transport", &summary, now);
            true
        }
        "client.suspend" => {
            suspend(st, raw);
            false
        }
        "app.quit" => {
            request_shutdown(st);
            true
        }
        "session.list" => {
            // FDR 0016: re-show the renderer as the session picker. The
            // listing blocks (one `posh list` per connected host, bounded by
            // the ssh connect timeout) — the session keeps running underneath.
            match crate::picker::rows(None, &crate::picker::default_group()) {
                Ok(rows) => {
                    if let Some(p) = st.palette.as_mut() {
                        p.show_picker(
                            &super::palette_view::picker_title(&crate::picker::stack_view()),
                            crate::picker::rows_json(&rows),
                            crate::picker::EMPTY,
                        );
                    }
                }
                Err(e) => st.notify.set_message(&format!("session list failed: {e}"), false, now),
            }
            false
        }
        "session.switch" => {
            // FDR 0016 re-dial: record the switch for the front door and end
            // this attach exactly as Quit does; `run()` re-attaches to the
            // target. A transition never kills, so there is no question to
            // ask first — the selection IS the answer.
            let Some(target) = params.get("target").and_then(Value::as_str) else {
                return false;
            };
            crate::picker::request_switch(target);
            request_shutdown(st);
            st.notify.set_message(&format!("switching to {target}\u{2026}"), true, now);
            true
        }
        "session.pop" => {
            // Stacked switching (FDR 0016): *Back* to the session this
            // viewport switched away from — the stack top, never named by the
            // renderer. An empty stack just says so.
            let Some(top) = crate::picker::stack_top().map(|e| e.target) else {
                st.notify.set_message(super::palette_view::no_back_notice(), false, now);
                return false;
            };
            if crate::picker::request_pop().is_none() {
                return false;
            }
            request_shutdown(st);
            st.notify.set_message(&format!("back to {top}\u{2026}"), true, now);
            true
        }
        _ => false, // unknown method: the renderer already closed; ignore
    }
}

/// $POSH_GRAB_MOUSE: whether to grab the wheel on the outer terminal when the
/// session app has no mouse mode of its own, translating wheel-up/down into
/// arrow keys client-side. Off by default — grabbing costs the outer
/// terminal's native click-to-select. See posh#50/#3/#28; the faithful
/// wheel→scrollback behavior is posh#43.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GrabMouse {
    Off,
    On,
}

impl GrabMouse {
    fn parse(value: Option<&str>) -> Result<GrabMouse> {
        match value {
            None | Some("") | Some("off") | Some("never") | Some("0") | Some("false") => {
                Ok(GrabMouse::Off)
            }
            Some("on") | Some("always") | Some("1") | Some("true") => Ok(GrabMouse::On),
            Some(other) => Err(Error::Msg(format!("unknown POSH_GRAB_MOUSE setting ({other})"))),
        }
    }
}

/// The per-invocation UDP entry. `handoff` is a live terminal takeover to
/// inherit (FDR 0019: the front door took over before the bootstrap and the
/// establish modal is already up); `None` takes over here, as before.
pub fn run(
    host: &str,
    port: u16,
    family: Family,
    agent_source: Option<std::path::PathBuf>,
    channels: bool,
    handoff: Option<Handoff>,
) -> Result<()> {
    util::check_utf8_locale("posh-client")?;

    // mosh convention: the key travels in the environment, never on argv
    // (argv is world-readable via ps).
    let key_str = std::env::var("POSH_KEY")
        .map_err(|_| Error::from("POSH_KEY environment variable not set"))?;
    std::env::remove_var("POSH_KEY");
    let key = Key::from_base64(key_str.trim())?;

    let (model, render, predict_overwrite, grab_mouse, echo_escalate) = client_env_config()?;

    let addr = resolve(host, port, family)?;
    let conn = Connection::client(addr, &key)?;

    // Handlers go in before raw mode and the takeover write: the first
    // byte on the tty is the outside world's readiness signal, and a
    // SIGTERM racing it must find the handler installed, not the default
    // disposition (github #48).
    util::install_client_signal_handlers();
    // SIGUSR2 dumps live transport state on demand (remote::diag); installed
    // here (not in the shared client bundle) so only the roaming client, which
    // consumes the flag in drive_client, arms it.
    util::install_sigusr2_handler();
    let raw = RawMode::enable(STDIN)?;
    // The alt-screen takeover (smcup) and the establish modal are the client
    // loop's (posh#195) — or the front door's, inherited through `handoff`
    // (FDR 0019); rmcup on exit belongs to whoever took over.
    let result = client_loop(
        Wire::Udp(Box::new(conn)),
        model,
        render,
        predict_overwrite,
        echo_escalate,
        grab_mouse,
        &raw,
        addr.port(),
        agent_source,
        host,
        channels,
        handoff,
    );
    drop(raw);
    eprintln!("\nposh: [client exited]");
    // Carry the remote session's exit status (EXIT_STATUS capability,
    // RFC 0001 §3) into our own, mirroring the local attach path (#18) — the
    // front door's `run()` exits with it, after the FDR 0016 stack has had
    // its say (an ended top session pops back rather than exiting).
    result.map(|_| ())
}

/// The M2 (`POSH_MUX_SESSIONS`) entry: the same foreground client —
/// prediction, rendering, scrollview, palette — driven over the mux
/// daemon's IPC session transport instead of a per-invocation UDP
/// connection. No key, no resolve, no ssh bootstrap; agent forwarding is
/// the endpoint's (the session side runs with it off, exactly like the M1
/// relay attach under the mux gate).
pub fn run_over_mux(
    transport: crate::remote::mux::MuxSessionTransport,
    host: &str,
    handoff: Option<Handoff>,
) -> Result<i32> {
    util::check_utf8_locale("posh-client")?;
    let (model, render, predict_overwrite, grab_mouse, echo_escalate) = client_env_config()?;

    util::install_client_signal_handlers();
    util::install_sigusr2_handler();
    let raw = RawMode::enable(STDIN)?;
    // smcup/rmcup are the client loop's or the inherited takeover's; see `run`.
    let result = client_loop(
        Wire::Mux(transport),
        model,
        render,
        predict_overwrite,
        echo_escalate,
        grab_mouse,
        &raw,
        0,
        None,
        host,
        false,
        handoff,
    );
    drop(raw);
    eprintln!("\nposh: [client exited]");
    result
}

/// The client's env-driven configuration, shared by both entry points
/// (`run` and `run_over_mux`) so a new knob can never drift between them.
/// Model selection: $POSH_PREDICTION_MODEL, falling back to the deprecated
/// $POSH_PREDICTION alias. Render style: $POSH_PREDICTION_RENDER (default
/// lookalike; `replace` is the original underline look).
fn client_env_config() -> Result<(PredictionModel, RenderStyle, bool, GrabMouse, bool)> {
    let model_env = std::env::var("POSH_PREDICTION_MODEL")
        .ok()
        .or_else(|| std::env::var("POSH_PREDICTION").ok());
    let model = PredictionModel::parse(model_env.as_deref()).map_err(Error::Msg)?;
    // Slow-link auto-escalation only ever governed the un-pinned default model
    // (adaptive → optimistic on a slow link). The default is now `always`, which
    // is already maximally aggressive AND pins the safety gate open, so there is
    // no startup model to escalate — the machine stays off (escalating `always`
    // down to `optimistic` would be a downgrade). Choosing `adaptive` at runtime
    // (palette `Echo: adaptive`) re-arms it via `on_explicit`; an explicit env
    // model still pins. So the machine governs at startup only for an explicit
    // `adaptive`, which pins anyway — i.e. never — but the guard keeps the intent
    // legible rather than relying on that coincidence.
    let echo_escalate = model == PredictionModel::Adaptive
        && echo_escalation_governs(model_env.as_deref(), predict::escalation_selected());
    let render_env = std::env::var("POSH_PREDICTION_RENDER").ok();
    let render = RenderStyle::parse(render_env.as_deref()).map_err(Error::Msg)?;
    // The show policy is read again inside `predict::build` (it rides the
    // renderer); validate it here so a typo errors at startup like the others.
    predict::ShowPolicy::parse(std::env::var("POSH_PREDICTION_SHOW").ok().as_deref())
        .map_err(Error::Msg)?;
    let predict_overwrite = std::env::var("POSH_PREDICTION_OVERWRITE")
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    let grab_mouse = GrabMouse::parse(std::env::var("POSH_GRAB_MOUSE").ok().as_deref())?;
    Ok((model, render, predict_overwrite, grab_mouse, echo_escalate))
}

/// How many recently applied visible dumps the client retains as diff bases
/// (posh#189). Matches the producer's outstanding window: a server never
/// anchors a frame further back than that.
const BASE_HISTORY_DEPTH: usize = 8;

/// `POSH_BASE_HISTORY`: retained-base apply (posh#189) is ON by default;
/// `0`/`off`/`false`/`no` opts out (the same spelling as the other gates),
/// restoring the strict `base == applied_num` rule.
fn base_history_gate() -> bool {
    !matches!(
        std::env::var("POSH_BASE_HISTORY").ok().as_deref(),
        Some("0") | Some("off") | Some("false") | Some("no")
    )
}

/// Remember a just-applied visible dump as a future diff base, bounded.
fn remember_base(st: &mut ClientState, frame_num: u64, dump: &[u8]) {
    if !st.base_history_on {
        return;
    }
    st.base_history.push((frame_num, dump.to_vec()));
    if st.base_history.len() > BASE_HISTORY_DEPTH {
        st.base_history.remove(0);
    }
}

/// Whether the slow-link escalation governs at startup: no model named in
/// the environment (unset or empty) AND the `POSH_ECHO_ESCALATE` gate on.
/// Pure so the env-pins rule is pinned without touching the process env.
fn echo_escalation_governs(model_env: Option<&str>, gate_on: bool) -> bool {
    gate_on && model_env.is_none_or(str::is_empty)
}

/// `pub(crate)` so the mux daemon (remote::mux, M1 Task 3) resolves its
/// bootstrap-reported host through the same system-then-tailnet path.
pub(crate) fn resolve(host: &str, port: u16, family: Family) -> Result<SocketAddr> {
    // System resolver first — this honors Tailscale MagicDNS when tailscaled
    // has wired it into the resolver (the default on most hosts).
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map(Iterator::collect)
        .unwrap_or_default();
    let pick = match family {
        Family::Inet => addrs.iter().find(|a| a.is_ipv4()),
        Family::Inet6 => addrs.iter().find(|a| a.is_ipv6()),
        // Prefer IPv4 (the common path for roaming UDP), fall back to v6.
        Family::Auto => addrs.iter().find(|a| a.is_ipv4()).or_else(|| addrs.first()),
    };
    if let Some(addr) = pick.copied() {
        return Ok(addr);
    }

    // Fallback: a tailnet MagicDNS name the system resolver couldn't reach
    // (MagicDNS off, a container, split-DNS). `tailnet::resolve` shells out to
    // `tailscale status --json` and degrades to None when unavailable.
    if let Some(ip) = crate::tailnet::resolve(host) {
        let family_ok = match family {
            Family::Inet => ip.is_ipv4(),
            Family::Inet6 => ip.is_ipv6(),
            Family::Auto => true,
        };
        if family_ok {
            return Ok(SocketAddr::new(ip, port));
        }
    }

    Err(Error::Msg(format!(
        "could not resolve {host} (system resolver and tailnet)"
    )))
}

/// The client's wire: its own per-invocation UDP connection (today's shape),
/// or the mux daemon's IPC session transport (M2, `POSH_MUX_SESSIONS`).
/// Pacing numbers come from the same clamps either way, so prediction and
/// the send cadence behave identically; structural I/O (send/receive)
/// branches at its two call sites.
enum Wire {
    /// Boxed: `Connection` is ~900 bytes (AEAD session + RTT estimator)
    /// against the transport's ~100, and `ClientState` embeds the enum.
    Udp(Box<Connection>),
    Mux(crate::remote::mux::MuxSessionTransport),
}

impl Wire {
    fn srtt(&self) -> f64 {
        match self {
            Wire::Udp(c) => c.srtt(),
            Wire::Mux(t) => t.srtt(),
        }
    }
    /// Whether `srtt` is a real measurement: the UDP estimator's first
    /// sample has landed, or (mux) a frame has carried the daemon's hint —
    /// before that the value is a placeholder the slow-link escalation must
    /// not act on.
    fn srtt_measured(&self) -> bool {
        match self {
            Wire::Udp(c) => c.srtt_measured(),
            Wire::Mux(t) => t.established(),
        }
    }
    fn rto(&self) -> u64 {
        match self {
            Wire::Udp(c) => c.rto(),
            Wire::Mux(t) => t.rto(),
        }
    }
    fn send_interval(&self) -> u64 {
        match self {
            Wire::Udp(c) => c.send_interval(),
            Wire::Mux(t) => t.send_interval(),
        }
    }
    fn bytes_tx(&self) -> u64 {
        match self {
            Wire::Udp(c) => c.bytes_tx(),
            Wire::Mux(t) => t.bytes_tx(),
        }
    }
    fn bytes_rx(&self) -> u64 {
        match self {
            Wire::Udp(c) => c.bytes_rx(),
            Wire::Mux(t) => t.bytes_rx(),
        }
    }
    fn raw_fd(&self) -> std::os::unix::io::RawFd {
        match self {
            Wire::Udp(c) => c.raw_fd(),
            Wire::Mux(t) => t.raw_fd(),
        }
    }
    /// The peer address (SIGUSR2 diag); a mux transport has none — its
    /// peer is the local daemon socket.
    fn remote(&self) -> Option<std::net::SocketAddr> {
        match self {
            Wire::Udp(c) => c.remote(),
            Wire::Mux(_) => None,
        }
    }
}

struct ClientState {
    wire: Wire,
    fragmenter: Fragmenter,
    /// RFC 0011 §6: this connection speaks the channel envelope (selected out
    /// of band via `POSH_CHANNELS`/`--channels`). Fixed for the connection's
    /// lifetime; `false` is the byte-identical baseline protocol.
    enveloped: bool,
    outbox: InputOutbox,
    rows: u16,
    cols: u16,
    flags: u8,
    last_send: u64,
    /// Wall-clock ms when we last decoded a frame from the server. Its age
    /// (now - last_heard) distinguishes a transport-dead freeze (server silent /
    /// path down) from an apply-stall (frames arriving, none applied) -- the
    /// first thing to check on a wedge. Mirrors the server's own last_heard.
    last_heard: u64,
    // Frame 0 is the implicit empty initial state.
    applied_num: u64,
    applied_data: Vec<u8>,
    /// Server screen state, rebuilt from the latest applied frame.
    server_term: Terminal,
    /// Local, partial, monotonically-growing accumulation of the session's
    /// primary-screen scrollback (RFC 0002 §3). Fed by `BODY_SCROLLBACK`
    /// frames; survives `Full` visible resets; cleared on a width resize.
    /// Rendered by the wheel scroll-view (FDR 0005): `compose_scroll_frame`
    /// reads a window of it when `scroll_offset > 0`.
    scrollback: ScrollbackRing,
    /// Set on resize to drop the `SCROLLBACK` advertisement for exactly the
    /// next outgoing message (RFC 0002 §4: a resize ceases scrollback so the
    /// server restarts appended-row counting afresh at the new width).
    suppress_scrollback_once: bool,
    /// Scrollback stream v2 (RFC 0009): the epoch we are accumulating in —
    /// adopted from the server's SCROLLBACK2 ack cap, `None` until the first
    /// ack arrives or after a local resize (stale in-flight bodies are
    /// discarded until the server, seeing our new size, opens a new epoch).
    sb2_epoch: Option<u8>,
    /// Cumulative v2 rows accepted this epoch (`T`, RFC 0009 §3) — includes
    /// rows the ring has since evicted; reported as `acked_sb_rows` in every
    /// outgoing SCROLLBACK2 entry. Never advances `applied_num`.
    sb2_rows: u64,
    /// RFC 0009 §3.1 (posh#225 Stage 4): the server's v2 extent in this
    /// epoch, each field the maximum seen; `None` until a frame carries
    /// one (an older server never sends it: a jump is then accepted and
    /// labelled not received). Cleared with the epoch.
    sb2_extent: Option<caps::Scrollback2Extent>,
    /// Bodies past a gap the server can still fill: held, not appended
    /// and not acked past until the resend arrives (RFC 0009 §3.1).
    sb2_held: sync::HeldRows,
    /// What the physical tty currently shows.
    last_drawn: Snapshot,
    /// False when the outer terminal state is unknown (startup, resize,
    /// Ctrl-L): the next frame repaints from scratch.
    initialized: bool,
    /// The wheel intent of the last live render, so the shared renderer tears
    /// the wheel-grab down (or re-arms it) on a want_wheel transition that is
    /// not also a mouse_mode change — an app entering the alt-screen without a
    /// mouse mode (github #106).
    last_wheel: bool,
    predict: Box<dyn Predictor>,
    renderer: Box<dyn PredictionRenderer>,
    /// Cached prediction config so the model can be rebuilt live (Ctrl-^ e
    /// cycles it). The trait objects above are swapped; these record what to
    /// rebuild from.
    predict_model: PredictionModel,
    predict_render: RenderStyle,
    predict_overwrite: bool,
    /// Slow-link auto-escalation of the default model to optimistic (FDR
    /// 0006 A/B): governs only while the model is the un-pinned adaptive
    /// default and `POSH_ECHO_ESCALATE` is on; ticked per server frame on
    /// the wire's SRTT.
    echo_escalation: predict::EchoEscalation,
    /// What the renderer actually did on the last compose (the screen-side
    /// gauge; `predict.stats()` describes the model's advice, not the screen).
    last_render: predict::RenderOutcome,
    /// Latest metric vector (RFC 0007), reassembled each compose while a GP
    /// species is active; the seam the evolved program reads once wired.
    #[allow(dead_code)] // consumed once the GP program is wired (RFC 0007 §7)
    last_metrics: predict::MetricVector,
    /// Latest decoded `CAP_METRICS` remote terminals (RFC 0007 §3), folded into
    /// `last_metrics` each compose. `NaN` until the server forwards them.
    remote_metrics: [f64; caps::METRICS_FIELDS],
    notify: NotificationEngine,
    /// $POSH_GRAB_MOUSE policy; on, intercepted wheel events become arrow keys
    /// instead of driving the scrollback scroll-view (the legacy posh#50 grab).
    grab_mouse: GrabMouse,
    /// Byte-fed state machine over the intercepted wheel: reports scroll ticks
    /// (default) or translates to arrows (grab); its persistent state
    /// reassembles sequences split across reads (posh#52).
    mouse_filter: MouseFilter,
    /// Rewrites a kitty-CSI-u palette key (`\x1b[54;5u`) to raw `0x1e` before the
    /// wheel filter and the byte loop, so Ctrl-^ opens the palette under kitty
    /// keyboard mode too (posh#131). Its carry reassembles a CSI-u split across
    /// reads. Sibling to `mouse_filter`: both are per-connection input state.
    palette_keys: PaletteKeyNormalizer,
    quit_pending: bool,
    shutdown_requested: bool,
    shutdown_requested_at: u64,
    shutdown_seen: bool,
    /// Remote session exit code from the EXIT_STATUS capability on the
    /// shutdown frame; 0 against baseline servers or on user-quit.
    exit_status: i32,
    /// Why the session ended (EXIT_CAUSE on the shutdown frame, posh#194);
    /// `None` when the far end did not say.
    exit_cause: Option<caps::SessionEnd>,
    /// (applied_num, server_term generation) at the last compose, plus
    /// whether any overlay was live then — the idle fast-path key. github #35.
    last_render_state: (u64, u64),
    last_render_overlays: bool,
    /// #wedge (#83): server_term generation at the last NON-empty tty paint, and
    /// the last generation a fast-path-skip-while-unpainted line was logged for
    /// (edge-trigger so the freeze doesn't firehose). A fast-path skip where
    /// `server_term.generation() != last_painted_gen` means content sits in the
    /// model that never reached the tty — the render-skip freeze fingerprint.
    last_painted_gen: u64,
    last_skip_log_gen: u64,
    /// Scroll-view position (FDR 0005): rows the viewport top sits above the
    /// live bottom. 0 = live view; > 0 freezes the live view and renders a
    /// window of `scrollback` via `compose_scroll_frame`.
    scroll_offset: usize,
    /// Idle fast-path key for the scroll view ([`scrollview::ScrollMemo`]) at
    /// the last scroll compose. None forces the next scroll frame to repaint.
    last_scroll_state: scrollview::ScrollMemo,
    /// Latest server-reported remote-PTY ECHO state (FLAG_ECHO). Gates
    /// optimistic local echo (FDR 0006); defaults off until the first frame.
    echo_on: bool,
    /// Latest server-reported debug-logging state (FLAG_SERVER_LOG, #3); drives
    /// the palette's "Server debug logging" command label. Off until reported.
    server_log_on: bool,
    /// Whether `new_frame`'s scroll-shortcut optimization is enabled (default
    /// on). The palette's "scroll-region optimization" toggle flips it; off
    /// forces full per-row repaints, avoiding the DECSTBM region scroll that
    /// leaves a stuck background on some terminals (posh#100).
    scroll_opt: bool,
    /// Pending keystroke timestamps for the input-latency gauge: (outbox
    /// end-offset after a stdin read, queue time ms). Drained as the server's
    /// `input_ack` covers each offset. Capped so a stalled link can't grow it.
    input_sent: VecDeque<(u64, u64)>,
    /// Frame-sync codec selection (`POSH_FRAMESYNC`, #15). Drives whether we
    /// advertise `CAP_MORPH` and which `applier` we route visible-frame bodies
    /// through. Defaults to DumpDiff (today's behavior) when the env is unset.
    framesync: framesync::FrameSync,
    /// Paced delivery (`POSH_PACED`, posh#225): whether every message
    /// advertises `CAP_PACED`. Read once at construction.
    paced: bool,
    /// Client-side codec that applies a received visible-frame body to
    /// `server_term`. DumpDiff reparses a fresh model; MorphDelta morphs the
    /// existing one in place (and falls back to a reparse for `Full` keyframes).
    applier: Box<dyn FrameApplier>,
    /// Optional performance instrumentation (POSH_DEBUG_LOG); inert when unset.
    stats: Stats,
    /// A keystroke the predictor was fed this iteration, awaiting its paint:
    /// the local-echo time-to-paint gauge (FDR 0006). Set by
    /// `process_user_input`, consumed by `render_to` in the same iteration.
    paint_pending: Option<PaintPending>,
    /// RFC 0013 §5.2: the session's activity label as last reported on a
    /// frame (`CAP_SESSION_ACTIVITY`, requested on every message; the daemon
    /// attaches it on the first request and on change). Feeds the default
    /// title (#193) and the About view. `None` against a pre-#193 daemon.
    session_activity: Option<caps::SessionActivity>,
    /// The session's kind as its daemon reported it on a frame
    /// (`CAP_SESSION_KIND`, id 20, once beside the first activity entry);
    /// `Unknown` against a daemon that predates it or a standalone server.
    /// Mirrored into `picker::set_current_kind` for the FDR 0016 stack.
    session_kind: SessionKind,
    /// RFC 0016 §2: the daemon offered push-cmd on this attach (reset by a
    /// re-home; the new daemon offers again).
    push_offered: bool,
    /// RFC 0016 §3/§5: an unanswered push-cmd request — its token and the
    /// deadline (ms) after which it is dropped. Rides every message.
    pending_push: Option<(u64, u64)>,
    /// The live debug banner (FDR 0007): on via the palette or
    /// `POSH_DEBUG_BANNER=1`; its text is rebuilt every
    /// [`DEBUG_BANNER_REFRESH_MS`] and composited under the connection banner.
    debug_banner: bool,
    banner: DebugBanner,
    /// The command-palette overlay renderer (Ctrl-^ p), spawned lazily on first
    /// summon and kept resident; `None` until then or if it can't be launched.
    palette: Option<Palette>,
    /// The pop notice's one-line banner while its RFC 0005 §3.6 view is up —
    /// shown instead if the renderer turns out to predate the view, dropped
    /// once the user dismisses it.
    pop_notice_banner: Option<String>,
    /// The connect-establishing modal (posh#195): a captured `crap-present`
    /// process whose rendered progress is composited (like the palette) onto the
    /// viewport until the first frame. `Some` from the immediate takeover until
    /// the establish resolves (first frame → `ok`, or timeout/abort → `not_ok`),
    /// then torn down and cleared. `None` off-tty / crap-present-not-found.
    establish: Option<crate::remote::connect_progress::CrapModal>,
    /// Live viewport recording (posh#197), toggled by the palette's Start/Stop
    /// recording (`record.set`); `None` unless recording. Tees output / input /
    /// resize into a `.castx`; finalized on `Drop`.
    record: Option<ViewportRecorder>,
    /// The last visible-frame body the applier rejected via `ReackAndWait`
    /// (#90/#94 forensics): `(rx_num, rx_base, kind, body_bytes)`. Captured to
    /// disk once per wedge episode so the divergent base can be analysed
    /// offline (`diag::capture_forensics`).
    last_reack: Option<(u64, u64, FrameKind, Vec<u8>)>,
    /// One-shot guard so a wedge writes a single forensic bundle, not one per
    /// retransmit (the reack loop fires constantly); reset when apply advances.
    forensic_captured: bool,
    /// posh#189: the visible dumps of recently applied frames, oldest first,
    /// bounded to [`BASE_HISTORY_DEPTH`]. A lossy server (the relay / mux
    /// bridge's session daemon) anchors every unacked frame at the last frame
    /// it saw ACKED, so under output faster than one round trip the second
    /// frame's base is behind `applied_num`. Holding the recent bases lets
    /// such a Diff apply — the server's diff from an older base still yields
    /// its current screen — instead of forcing a RESYNC and a Full keyframe
    /// per burst (mosh keeps its recent states for the same reason).
    base_history: Vec<(u64, Vec<u8>)>,
    /// `POSH_BASE_HISTORY` gate (default on; 0/off/false/no opts out).
    base_history_on: bool,
    /// Whether to advertise CAP_DIAG so the server piggybacks its transport
    /// state (#6). True only in a debug posture (POSH_DEBUG_LOG set, or
    /// POSH_WEDGE_WATCHDOG EXPLICITLY on — the watchdog default (#117) does not
    /// count), so a default session never asks and the server pays no per-frame
    /// overhead. Computed once from `stats` at startup.
    want_server_diag: bool,
    /// Latest server transport state from CAP_DIAG (#6), surfaced in the SIGUSR2
    /// dump so a wedge shows both sides. `None` until the server first reports
    /// (only when we advertised CAP_DIAG); never sent on a default session.
    last_server_diag: Option<caps::ServerDiag>,
    /// When the latest `last_server_diag` report arrived (`now_ms` clock), so
    /// the About view shows the cached state's age. 0 = never.
    last_server_diag_at: u64,
    /// RFC 0013: the far end's identity, requested on every message until
    /// held (and re-requested after a resync — the server behind the address
    /// may have been replaced). Backs the About "remote" section.
    server_ident: Option<caps::ServerIdent>,
    /// RFC 0013 §2: the palette-armed on-demand state window — the About
    /// command arms it ([`STATE_REQUEST_WINDOW_MS`]); messages advertise
    /// `CAP_SERVER_STATE` while `now_ms() <` this deadline. 0 = unarmed.
    state_request_until: u64,
    /// SSH agent forwarding (FDR 0004): the local-agent proxy + the
    /// bidirectional agent byte stream, and whether the server has advertised
    /// AGENT_FORWARD yet (gates our own AGENT_DATA/ACK; caps don't persist, so
    /// this latches once seen). `None` proxy == forwarding off this connection.
    agent: Option<crate::remote::agent::AgentClient>,
    agent_stream: sync::AgentStream,
    agent_seen: bool,
    /// RFC 0011 §5: on ENVELOPED connections agent traffic rides per-channel
    /// `agent`-kind instructions through this adapter instead of the retired
    /// CAP_AGENT_* entries (§7). `Some` iff enveloped AND forwarding is on;
    /// baseline connections keep the capability path bit-for-bit.
    agent_mux: Option<crate::remote::agent::AgentChannelMux>,
    /// Per-request agent-use notice (FDR 0004; #96): the rate-limited banner
    /// shown when a forwarded-agent channel opens. `Some` only when forwarding
    /// is active (it rides on the proxy and owns the host name it reports).
    agent_notice: Option<crate::remote::agent::AgentNotice>,
    /// Edge-detect latch for the server's FLAG_WEDGE (#wedge): true once the
    /// sticky stall banner has been raised for the current capture episode, reset
    /// when the flag clears so a later episode re-raises it.
    wedge_seen: bool,
    /// RFC 0014 §2.3: the model was pinned by a palette `Echo:` command (an
    /// env pin is derived: gate on, not governing, not this).
    echo_pinned_palette: bool,
    /// RFC 0014 §1.2: when `CLIENT_IDENT` last rode a message (`now_ms`);
    /// 0 = never, so the first message carries it.
    ident_sent_at: u64,
    /// RFC 0014 §2.5: the `CLIENT_STATE` last sent and when, for the
    /// change-driven + heartbeat cadence. `None` = never sent.
    state_sent: Option<(ClientIntrospection, u64)>,
    /// Wall-clock start of this client process, the `CLIENT_IDENT` anchor.
    start_unix_ms: u64,
    /// posh#168: why this invocation's M2 session channel fell back to a
    /// per-invocation connection (`note_mux_fallback`), so About can say so
    /// after the attach-time warning has scrolled away. `None` when no
    /// fallback happened.
    mux_fallback: Option<String>,
}

/// The M2 fallback reason for this process, noted by the attach path before
/// the per-invocation connection's `ClientState` exists (posh#168).
static MUX_FALLBACK_REASON: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Records why the M2 session channel fell back (posh#168); the first
/// fallback of the invocation is the one kept.
pub fn note_mux_fallback(reason: String) {
    let _ = MUX_FALLBACK_REASON.set(reason);
}

#[allow(clippy::too_many_arguments)]
fn client_loop(
    wire: Wire,
    model: PredictionModel,
    render: RenderStyle,
    predict_overwrite: bool,
    echo_escalate: bool,
    grab_mouse: GrabMouse,
    raw: &RawMode,
    port: u16,
    agent_source: Option<std::path::PathBuf>,
    host: &str,
    enveloped: bool,
    handoff: Option<Handoff>,
) -> Result<i32> {
    util::set_nonblocking(STDIN)?;

    let (rows, cols) = pty::term_size(STDOUT);
    let now = now_ms();
    let (predict, renderer) = predict::build(model, render, predict_overwrite);
    // Frame-sync codec (#15): opt into MorphDelta with POSH_FRAMESYNC=morph;
    // unset/empty/other stays on DumpDiff (today's behavior, default-off).
    let framesync = framesync::FrameSync::parse(std::env::var("POSH_FRAMESYNC").ok().as_deref());
    let applier = framesync.applier();
    // Request server transport-state piggyback (#6) only in a debug posture, so
    // a default session never negotiates it. The watchdog RECOVERY is default-on
    // (#117), so the posture signal is an EXPLICIT POSH_WEDGE_WATCHDOG, not the
    // watchdog being armed.
    let stats = Stats::new();
    let want_server_diag = stats.enabled() || stats.wedge_watchdog_explicit();
    let mut st = ClientState {
        wire,
        fragmenter: Fragmenter::new(),
        enveloped,
        outbox: InputOutbox::new(),
        rows,
        cols,
        flags: 0,
        last_send: 0,
        last_heard: now,
        applied_num: 0,
        applied_data: Vec::new(),
        server_term: Terminal::with_scrollback(rows, cols, 0),
        scrollback: ScrollbackRing::new(SCROLLBACK_RING_DEPTH),
        suppress_scrollback_once: false,
        sb2_epoch: None,
        sb2_rows: 0,
        sb2_extent: None,
        sb2_held: sync::HeldRows::default(),
        last_drawn: Snapshot::blank(rows, cols),
        initialized: false,
        last_wheel: false,
        predict,
        renderer,
        predict_model: model,
        predict_render: render,
        predict_overwrite,
        echo_escalation: predict::EchoEscalation::new(echo_escalate),
        last_render: predict::RenderOutcome::default(),
        last_metrics: predict::MetricVector::unavailable(),
        remote_metrics: [f64::NAN; caps::METRICS_FIELDS],
        notify: NotificationEngine::new(now),
        grab_mouse,
        mouse_filter: MouseFilter::default(),
        palette_keys: PaletteKeyNormalizer::default(),
        quit_pending: false,
        shutdown_requested: false,
        shutdown_requested_at: 0,
        shutdown_seen: false,
        exit_status: 0,
        exit_cause: None,
        last_render_state: (u64::MAX, u64::MAX),
        last_render_overlays: false,
        last_painted_gen: 0,
        last_skip_log_gen: u64::MAX,
        scroll_offset: 0,
        last_scroll_state: None,
        echo_on: false,
        server_log_on: false,
        scroll_opt: true,
        input_sent: VecDeque::new(),
        framesync,
        paced: crate::session::paced_selected(),
        applier,
        stats,
        paint_pending: None,
        session_activity: None,
        session_kind: SessionKind::Unknown,
        push_offered: false,
        pending_push: None,
        debug_banner: debug_banner_env(),
        banner: DebugBanner::default(),
        palette: None,
        pop_notice_banner: None,
        establish: None,
        record: None,
        last_reack: None,
        forensic_captured: false,
        base_history: Vec::new(),
        base_history_on: base_history_gate(),
        want_server_diag,
        last_server_diag: None,
        last_server_diag_at: 0,
        server_ident: None,
        state_request_until: 0,
        // Agent forwarding (FDR 0004): the proxy forwards the resolved source
        // socket; `None` source == forwarding off this connection. The notice
        // (FDR 0004; #96) rides with the proxy — armed only when forwarding is
        // on, reading POSH_AGENT_NOTICE for its silence default and owning the
        // host name it reports.
        agent_notice: agent_source
            .as_ref()
            .map(|_| crate::remote::agent::AgentNotice::from_env(host)),
        // RFC 0011 §5: the enveloped carriage for the proxy's channels.
        agent_mux: (enveloped && agent_source.is_some())
            .then(crate::remote::agent::AgentChannelMux::new_client),
        agent: agent_source.map(crate::remote::agent::AgentClient::new),
        agent_stream: sync::AgentStream::new(),
        agent_seen: false,
        wedge_seen: false,
        echo_pinned_palette: false,
        ident_sent_at: 0,
        state_sent: None,
        start_unix_ms: unix_now_ms(),
        mux_fallback: MUX_FALLBACK_REASON.get().cloned(),
    };
    // RFC 0007: collect the compute-timing terminals when a GP species is the
    // startup model, independent of POSH_DEBUG_LOG.
    st.stats.set_gp_active(is_gp_species(model));
    // An inherited takeover (FDR 0019): the front door already holds the alt
    // screen and painted the establish modal; continue compositing that modal
    // and diff the first frame against what it drew (unless the terminal was
    // resized in between, when a full repaint is due anyway). Otherwise
    // drive_client takes over the terminal immediately itself and, while
    // establishing, shows the connect progress as a command-palette-style
    // modal overlay (posh#195): a captured `crap-present` process it spawns.
    let inherited = handoff.is_some();
    if let Some(h) = handoff {
        st.establish = h.modal;
        if (h.last_drawn.rows, h.last_drawn.cols) == (rows, cols) {
            st.last_drawn = h.last_drawn;
            st.initialized = h.initialized;
        }
    }
    let result = drive_client(&mut st, raw, port, host, inherited);
    // Tear down the palette renderer (if any) before the final stats flush.
    if let Some(p) = st.palette.take() {
        p.shutdown();
    }
    // One final summary regardless of how the loop exited (graceful, timeout,
    // or error), so the log always ends with the last-observed transport state.
    let now = now_ms();
    let predict_stats = st.predict.stats();
    st.stats.final_client(
        now,
        ClientGauges {
            srtt: st.wire.srtt(),
            rto: st.wire.rto(),
            send_interval: st.wire.send_interval(),
            predict: predict_sample(&predict_stats),
            srtt_trig: predict_stats.srtt_trigger,
            bytes_rx: st.wire.bytes_rx(),
            bytes_tx: st.wire.bytes_tx(),
        },
    );
    result
}

/// The establish modal's success resolution (posh#195): on the first frame,
/// finish the ndjson-crap stream with the `ok` verdict (so `crap-present`
/// renders it and exits) and tear the modal down. Clearing `st.establish`
/// dismisses the overlay; the alt screen is already ours (immediate takeover),
/// so there is no deferred smcup here. Idempotent via `Option::take`.
fn establish_done_ok(st: &mut ClientState) {
    if let Some(mut m) = st.establish.take() {
        m.ok();
        m.teardown();
    }
}

/// Drives the client event loop until detach, shell exit, timeout, or error.
/// Split from `client_loop` so the final stats flush runs on every exit path.
/// Takes over the alt screen IMMEDIATELY and, while establishing, shows the
/// connect progress as a command-palette-style modal overlay (posh#195): a
/// captured `crap-present` process (`st.establish`) composited each frame,
/// dismissed on the first frame. `source` labels the establish/verdict lines.
/// With `inherited` the front door's takeover owns smcup/rmcup and already
/// supplied the modal (`st.establish`), so neither happens here.
fn drive_client(
    st: &mut ClientState,
    raw: &RawMode,
    port: u16,
    source: &str,
    inherited: bool,
) -> Result<i32> {
    let mut assembly = FragmentAssembly::new();

    // Connect diagnostics (mosh stmclient): before the first authentic
    // frame, hint after 250ms and give up after POSH_CONNECT_TMOUT seconds
    // (default 15, 0 disables) instead of waiting forever on a firewalled
    // port or a server that failed to start.
    let started = now_ms();
    let connect_timeout: u64 = std::env::var("POSH_CONNECT_TMOUT")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(|s| s.saturating_mul(1000))
        .unwrap_or(15_000);
    let connect_timeout = first_frame_deadline_ms(
        connect_timeout,
        match &st.wire {
            Wire::Udp(_) => None,
            Wire::Mux(t) => Some(t.endpoint_state()),
        },
        std::env::var("POSH_MUX_FALLBACK_TMOUT").ok().as_deref(),
    );
    let mut heard = false;

    // Immediate takeover (posh#195): open the alt screen NOW, then show the
    // connect progress as a palette-style modal overlay composited onto the
    // (empty, greyed) viewport until the first frame. The establish modal is a
    // captured `crap-present` process fed ndjson-crap; `None` off-tty / binary
    // not found, in which case there is just no overlay (the "Last contact"
    // banner covers that case). rmcup on exit is unconditional (we always took
    // over). smcup/rmcup live here, not in run/run_over_mux — unless the
    // takeover was inherited from the front door (FDR 0019).
    if !inherited {
        write_display_control("smcup (connect)", &display::open());
        st.establish = crate::remote::connect_progress::CrapModal::spawn(source, st.rows, st.cols);
    }

    // Hello: teaches the server our address and terminal size.
    send_message(st);
    let fast_establish = fast_establish_from(std::env::var("POSH_FAST_ESTABLISH").ok().as_deref());

    let result: Result<i32> = 'client: loop {
        let iter_start = st.stats.instrument().then(Instant::now);
        st.stats.note_loop_iter();
        let now = now_ms();
        let mut deadline = session_send_due_at(
            st.last_send,
            st.wire.rto(),
            !st.outbox.is_empty() || st.flags != 0,
            fast_establish && !heard,
            matches!(st.wire, Wire::Mux(_)),
        );
        deadline = deadline.min(now + st.notify.wait_time(now));
        if st.predict.needs_timer()
            || (st.predict_render == RenderStyle::Lookalike && st.predict.active())
        {
            // Outstanding predictions need 50ms ticks for glitch detection —
            // and, under the look-alike style, to repaint the shimmer.
            deadline = deadline.min(now + 50);
        }
        if st.debug_banner {
            deadline = deadline.min(st.banner.next_at.max(now));
        }
        if !heard {
            // Pre-contact: tick for the 250ms hint / connect timeout.
            deadline = deadline.min(now + 250);
        }
        // RFC 0011 §5: wake in time for the agent mux's fresh sends and RTO
        // retransmissions even with no fd activity.
        if let Some(d) = st
            .agent_mux
            .as_ref()
            .and_then(|m| m.next_deadline(st.wire.rto()))
        {
            deadline = deadline.min(d.max(now));
        }
        let timeout = deadline.saturating_sub(now).min(1000) as i32;

        let mut fds = vec![
            // Once winding down, stdin is not polled (fd -1): a hung-up tty
            // is readable at EOF on every poll and would spin the loop for
            // the whole shutdown grace (posh#283).
            util::pollfd(if st.shutdown_requested { -1 } else { STDIN }, libc::POLLIN),
            util::pollfd(st.wire.raw_fd(), libc::POLLIN),
        ];
        // Poll the palette renderer's fds (its PTY + control socket) while it is
        // resident, so its output drains and selections are seen promptly.
        let palette_base = st.palette.as_ref().map(|p| {
            let base = fds.len();
            fds.push(util::pollfd(p.master_fd(), libc::POLLIN));
            fds.push(util::pollfd(p.ctrl_fd(), libc::POLLIN));
            base
        });
        // Agent-forwarding channel fds (FDR 0004): the local-agent connections
        // the proxy has open. `agent_base`/count map their `revents` back.
        let (agent_base, agent_count) = match &st.agent {
            Some(a) => {
                let agent_fds = a.pollfds();
                let base = fds.len();
                fds.extend_from_slice(&agent_fds);
                (base, agent_fds.len())
            }
            None => (usize::MAX, 0),
        };
        let mut send_now = false;
        let poll_start = st.stats.instrument().then(Instant::now);
        match util::poll(&mut fds, timeout) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => break 'client Err(e.into()),
        }
        let idle_us = poll_start.map_or(0, |t| t.elapsed().as_micros() as u64);

        if util::take_flag(&util::SIGWINCH_RECEIVED) {
            let size = pty::term_size(STDOUT);
            // A SIGWINCH does not guarantee the geometry changed; terminals and
            // multiplexers deliver redundant same-size WINCHes. Acting on those
            // dropped the scrollback ring and forced a resync for no reason (the
            // no-detach backscroll reset, posh#134). Skip the whole body when the
            // size is unchanged; only a real resize reflows/repaints/re-syncs.
            let changed = size != (st.rows, st.cols);
            if util::log_active() {
                util::log_write(
                    "winch",
                    &format!(
                        "SIGWINCH {}x{} -> {}x{} changed={changed}",
                        st.rows, st.cols, size.0, size.1,
                    ),
                );
            }
            if changed {
                st.rows = size.0;
                st.cols = size.1;
                if let Some(p) = st.palette.as_mut() {
                    p.resize(st.rows, st.cols);
                }
                if let Some(m) = st.establish.as_mut() {
                    m.resize(st.rows, st.cols);
                }
                // Viewport recording (posh#197): record the resize so replay
                // geometry follows the live terminal.
                if let Some(rec) = st.record.as_mut() {
                    rec.resize(st.cols, st.rows);
                }
                st.predict.reset();
                st.initialized = false; // full repaint at the new size
                // posh#189: retained bases are dumps at the OLD size; a diff
                // against one would rebuild a wrong-size screen.
                st.base_history.clear();
                reset_history_for_own_resize(st);
                send_now = true;
            }
        }

        if util::take_flag(&util::SIGTERM_RECEIVED) {
            // SIGTERM/SIGINT/SIGHUP: wind down through the normal shutdown
            // handshake so run() restores the tty and the server hangs up
            // the shell instead of lingering until the network timeout.
            request_shutdown(st);
            send_now = true;
        }

        if util::take_flag(&util::SIGCONT_RECEIVED) {
            // Resumed after SIGSTOP/fg: the outer terminal state is unknown.
            st.initialized = false;
        }

        // SIGUSR2: snapshot live transport state to the diagnostic sink. Goes to
        // a file, never the tty — stdout is the alternate-screen TUI and stderr
        // is the user's outer shell, so writing either would corrupt the display.
        if util::take_flag(&util::SIGUSR2_RECEIVED) {
            dump_client_state(st, now);
        }

        // Keystrokes -> quit sequence / prediction / reliable input stream.
        if fds[0].revents & libc::POLLIN != 0 {
            let mut buf = [0u8; 4096];
            // The time-to-paint clock starts here: the earliest point after
            // poll woke for the keystroke (the kernel's queueing delay before
            // that is invisible from userspace).
            let key_at = Instant::now();
            match util::read_fd(STDIN, &mut buf) {
                Ok(0) => {
                    if stdin_eof(st) {
                        send_now = true;
                    }
                }
                Ok(n) => {
                    if process_user_input(st, &buf[..n], key_at) {
                        send_now = true;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => break 'client Err(e.into()),
            }
        }

        // Server frames. One receive step per turn, wire-agnostic: a raw
        // datagram to assemble (UDP), a whole frame / a close (mux IPC), or
        // dry/dead — so the frame-processing tail below borrows `st` freely.
        if fds[1].revents & libc::POLLIN != 0 {
            enum Rx {
                Datagram(Vec<u8>),
                Frame(Vec<u8>),
                Closed(Vec<u8>),
                /// FDR 0012 §3.1: the bridge re-homed this viewport onto
                /// another session (M2 only — the relay deliberately sends
                /// no such notice and is being retired, ADR 0007).
                Switched(String),
                Skip,
                Dry,
                Dead,
            }
            loop {
                let rx = match &mut st.wire {
                    Wire::Udp(c) => match c.recv() {
                        Ok(Some(p)) => Rx::Datagram(p),
                        Ok(None) => Rx::Skip,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Rx::Dry,
                        Err(_) => Rx::Dead,
                    },
                    Wire::Mux(t) => match t.next_event() {
                        Some(crate::remote::mux::MuxSessionEvent::Frame(b)) => Rx::Frame(b),
                        Some(crate::remote::mux::MuxSessionEvent::Closed(p)) => Rx::Closed(p),
                        Some(crate::remote::mux::MuxSessionEvent::Switched(t)) => Rx::Switched(t),
                        None => Rx::Dry,
                    },
                };
                match rx {
                    Rx::Switched(wire_target) => {
                        // DEFECT B: a roaming viewport's `current` used to
                        // freeze at whatever it attached to, because nothing
                        // on this path ever recorded a re-home. `entered`
                        // records it AND pushes the session left behind, so
                        // *Back* returns there.
                        //
                        // The wire target is `[group/]session` on the host
                        // this connection already names, so it is spelled
                        // back into an RFC 0001 target the same way the
                        // attach entry points spell theirs.
                        let (group, name) = match wire_target.split_once('/') {
                            Some((g, n)) => (Some(g), n),
                            None => (None, wire_target.as_str()),
                        };
                        crate::picker::entered(&crate::picker::target_for(
                            Some(source),
                            group,
                            name,
                        ));
                        note_rehome(st, now_ms());
                        continue;
                    }
                    Rx::Skip => continue,
                    Rx::Dry => break,
                    Rx::Dead => break,
                    Rx::Closed(payload) => {
                        // The mux channel is over. If it ESTABLISHED (a
                        // frame ever arrived), the remote daemon exited or
                        // the endpoint tore down — the session survives in
                        // its daemon and this attach ends like a
                        // server-side shutdown. A close BEFORE any frame is
                        // a failed establishment (remote refusal, dead
                        // peer, open timeout): an Err, so the caller runs
                        // its per-invocation fallback instead of exiting 0.
                        if !payload.is_empty() {
                            util::log_write(
                                "info",
                                &format!(
                                    "mux session closed: {}",
                                    String::from_utf8_lossy(&payload)
                                ),
                            );
                        }
                        let established = match &st.wire {
                            Wire::Mux(t) => t.established(),
                            Wire::Udp(_) => true,
                        };
                        if !established {
                            break 'client Err(Error::Msg(format!(
                                "mux session closed before establishing: {}",
                                String::from_utf8_lossy(&payload)
                            )));
                        }
                        // FDR 0016 auto-pop: `mux_channel_close_end` decides,
                        // from `st`, whether an established channel closing
                        // under us is a Quit (we asked to leave), an Ended (the
                        // shell exited — a FLAG_SHUTDOWN frame carried the
                        // status+cause, or a pre-posh#194 bridge's raw
                        // `Tag::Exit` bytes ride the close), or a Lost.
                        if let Some(end) = mux_channel_close_end(
                            st.shutdown_requested,
                            st.shutdown_seen,
                            st.exit_status,
                            st.exit_cause,
                            &payload,
                        ) {
                            if let crate::picker::AttachEnd::Ended { code, .. } = end {
                                st.exit_status = code;
                            }
                            crate::picker::note_attach_end(end);
                        }
                        break 'client Ok(st.exit_status);
                    }
                    Rx::Frame(bytes) => {
                        let Ok(frame) = ServerFrame::decode(&bytes) else {
                            continue;
                        };
                        st.last_heard = now_ms();
                        if !heard {
                            heard = true;
                            establish_done_ok(st);
                            first_frame(st, now_ms());
                        }
                        if process_frame(st, &frame) {
                            send_now = true;
                        }
                    }
                    Rx::Datagram(payload) => {
                        let Ok(frag) = sync::Fragment::from_bytes(&payload) else {
                            continue;
                        };
                        let Some(assembled) = assembly.add(frag) else {
                            continue;
                        };
                        // RFC 0011 §2/§3.2 (enveloped mode only): a malformed
                        // envelope or a foreign channel discards the
                        // instruction, never the connection. Admitted
                        // instructions dispatch by channel kind.
                        let Some((chan, message)) =
                            channel::open_any_instruction(st.enveloped, &assembled)
                        else {
                            util::log_write(
                                "warn",
                                "discarded instruction: bad envelope or foreign channel",
                            );
                            continue;
                        };
                        if chan.kind() == channel::KIND_AGENT {
                            handle_agent_instruction(st, chan, message);
                            continue;
                        }
                        if chan != channel::SESSION_CHANNEL {
                            // M2 mux session ordinals (>= 2) are not this
                            // loop's session — ignore, never feed the frame
                            // path (the gate admits them for the mux loops).
                            continue;
                        }
                        let Ok(frame) = ServerFrame::decode(message) else {
                            continue;
                        };
                        st.last_heard = now_ms();
                        if !heard {
                            heard = true;
                            establish_done_ok(st);
                            first_frame(st, now_ms());
                        }
                        if process_frame(st, &frame) {
                            send_now = true; // ack the new state promptly
                        }
                    }
                }
            }
        }

        // Agent-forwarding channels (FDR 0004): read local-agent reply bytes
        // and frame them onto the outbound carriage. `read_channels` scans
        // every channel, so a single signalled agent fd drives it.
        if agent_base != usize::MAX {
            if let Some(agent) = st.agent.as_mut() {
                let readable = (agent_base..agent_base + agent_count)
                    .any(|i| fds[i].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0);
                if readable {
                    let recs = agent.read_channels();
                    match st.agent_mux.as_mut() {
                        // Enveloped (RFC 0011 §5): onto the per-channel
                        // outboxes; the §4.1-ordered send below ships them
                        // this iteration.
                        Some(mux) => mux.queue_records(&recs),
                        None => {
                            for rec in recs {
                                st.agent_stream.send(&rec);
                                send_now = true; // flush agent chunks promptly (design §2)
                            }
                        }
                    }
                }
            }
        }

        // Palette overlay: drain the renderer's screen so the next compose
        // reflects it, and act on any selection/cancel it reported.
        if let Some(base) = palette_base {
            if fds[base].revents & libc::POLLIN != 0 {
                if let Some(p) = st.palette.as_mut() {
                    p.pump();
                }
            }
            if fds[base + 1].revents & libc::POLLIN != 0 {
                match st.palette.as_mut().map(Palette::poll_events) {
                    Some(PaletteEvent::Action { method, params }) => {
                        st.pop_notice_banner = None;
                        if dispatch_palette_action(st, raw, &method, &params, now_ms()) {
                            send_now = true;
                        }
                        st.initialized = false; // palette closed -> repaint session
                    }
                    Some(PaletteEvent::Cancelled) => {
                        st.pop_notice_banner = None; // acknowledged
                        st.initialized = false; // palette closed -> repaint session
                    }
                    // A renderer that predates the view refused it (RFC 0005
                    // §3.5/§3.6): if that was the pop notice, degrade to its
                    // one-line banner.
                    Some(PaletteEvent::ViewRejected) => {
                        if let Some(banner) = st.pop_notice_banner.take() {
                            st.notify.set_message(&banner, false, now_ms());
                        }
                        st.initialized = false; // palette closed -> repaint session
                    }
                    Some(PaletteEvent::Copy) => {
                        // Dialog copy (#99): the renderer can't reach the real
                        // terminal, so emit the OSC 52 here with the body we sent.
                        let body = st
                            .palette
                            .as_ref()
                            .map(|p| p.dialog_body().to_string())
                            .unwrap_or_default();
                        if !body.is_empty() {
                            let osc = format!(
                                "\x1b]52;c;{}\x1b\\",
                                posh_term::base64::encode(body.as_bytes())
                            );
                            let _ = util::write_all_retry(STDOUT, osc.as_bytes(), 1000);
                        }
                    }
                    _ => {}
                }
            }
        }

        // Establish modal (posh#195): drain crap-present's PTY each iteration so
        // the composited spinner advances (its fd is not in the poll set). A
        // cheap no-op once torn down at the first frame; compose recomposites
        // every iteration while it is `Some` (overlays_live), so the updated
        // screen is picked up without an explicit repaint arm.
        if let Some(m) = st.establish.as_mut() {
            m.pump();
        }

        let now = now_ms();
        if !heard {
            let waited = now.saturating_sub(started);
            if connect_timeout > 0 && waited >= connect_timeout {
                break 'client Err(match &st.wire {
                    Wire::Udp(_) => Error::Msg(format!(
                        "Timed out waiting for server on UDP port {port}."
                    )),
                    // The mux channel never got its first frame: the daemon's
                    // wire is most likely mid-reconnect (posh#162). Worded as
                    // a not-established outcome so the front door's
                    // per-invocation fallback fires (it can answer an agent
                    // prompt on the tty, which the daemon's bootstrap cannot).
                    Wire::Mux(_) => Error::Msg(format!(
                        "mux session not established within {}s (mux daemon reconnecting?)",
                        connect_timeout / 1000
                    )),
                });
            }
            // While the establish modal is up it IS the connect feedback, so
            // don't also raise our own "Nothing received" banner. When there is
            // no modal (off-tty / crap-present absent) the banner is the only
            // feedback, so it still fires.
            if st.establish.is_none() && waited >= 250 && st.notify.message().is_empty() {
                let waiting_on = match &st.wire {
                    Wire::Udp(_) => format!("Nothing received from server on UDP port {port}."),
                    Wire::Mux(_) => "Nothing received over the mux session channel yet.".to_string(),
                };
                st.notify.set_message(&waiting_on, true, now);
            }
        }
        // Render every iteration (posh#195 immediate takeover): while
        // establishing this composites the palette-style establish modal onto
        // the greyed viewport; once the first frame lands the modal is dismissed
        // (`st.establish` cleared) and we render the live session as usual.
        render(st, now);
        // Apply-stall detector (#wedge): a visible model frozen past the
        // threshold while diff frames keep arriving. Detection is unconditional
        // and cheap; the log line inside is POSH_DEBUG_LOG-gated.
        let wedged = st.stats.check_wedge(
            now,
            st.server_term.generation(),
            st.applied_num,
            st.framesync.label(),
        );
        if wedged && st.stats.wedge_watchdog() {
            // #117 default-on auto-recovery (opt out: POSH_WEDGE_WATCHDOG=0): a
            // frozen model with frames still arriving is a stall some silent-drop
            // apply path let through (stale-drop, scrollback/base mismatch,
            // repeated dup/nochange, a transport-side stall) — the uniform net
            // over the whole #95/#117 class. Capture forensics if a body is
            // pending, arm the diagnostic sink, and force a resync to break it.
            // Fires once per episode (check_wedge latches until the model
            // advances), so a long freeze cannot storm resyncs.
            if let Some(reack) = st.last_reack.as_ref() {
                let _ = diag::capture_forensics(st.applied_num, &st.applied_data, reack);
            }
            let _ = diag::enable_logging("client");
            st.flags |= sync::CLIENT_FLAG_RESYNC;
        }
        let predict_stats = st.predict.stats();
        st.stats.flush_client(
            now,
            ClientGauges {
                srtt: st.wire.srtt(),
                rto: st.wire.rto(),
                send_interval: st.wire.send_interval(),
                predict: predict_sample(&predict_stats),
                srtt_trig: predict_stats.srtt_trigger,
                bytes_rx: st.wire.bytes_rx(),
                bytes_tx: st.wire.bytes_tx(),
            },
        );

        let session_due = send_now
            || now
                >= session_send_due_at(
                    st.last_send,
                    st.wire.rto(),
                    !st.outbox.is_empty() || st.flags != 0,
                    fast_establish && !heard,
                    matches!(st.wire, Wire::Mux(_)),
                );
        // RFC 0011 §4.1 sender discipline: the pending session message (if
        // one is due) goes first, then the agent mux's instructions — which
        // also flow on message-less iterations. Baseline mode has no mux, so
        // this reduces to exactly the old send_message call.
        let session = session_due.then(|| encode_message(st));
        let rto = st.wire.rto();
        for (chan, payload) in
            crate::remote::agent::iteration_sends(session, st.agent_mux.as_mut(), now, rto)
        {
            match &mut st.wire {
                Wire::Udp(c) => {
                    let wire = channel::seal_on(st.enveloped, chan, &payload);
                    for frag in st
                        .fragmenter
                        .make_fragments(&wire, sync::FRAGMENT_CONTENTS_MAX)
                    {
                        let _ = c.send(&frag.to_bytes());
                    }
                }
                // The mux path has no agent mux (the endpoint owns agent
                // forwarding), so this is exactly the session message.
                Wire::Mux(t) => t.send_msg(&payload),
            }
        }

        if st.shutdown_seen {
            // Shell exited (or our quit was acknowledged); the final-state
            // ack went out just above. FDR 0016 auto-pop reads WHY: the
            // session ended on its own, or we asked (quit / switch / signal).
            crate::picker::note_attach_end(if st.shutdown_requested {
                crate::picker::AttachEnd::Quit
            } else {
                crate::picker::AttachEnd::Ended {
                    code: st.exit_status,
                    cause: st.exit_cause,
                }
            });
            break 'client Ok(st.exit_status);
        }
        if st.shutdown_requested && now.saturating_sub(st.shutdown_requested_at) >= SHUTDOWN_GRACE {
            crate::picker::note_attach_end(crate::picker::AttachEnd::Quit);
            break 'client Ok(0); // server unreachable; leave anyway
        }

        // Per-iteration loop timing (perf instrumentation): busy = the whole
        // iteration minus the poll wait.
        if let Some(start) = iter_start {
            let total = start.elapsed().as_micros() as u64;
            st.stats.record_loop_iter(total.saturating_sub(idle_us), idle_us);
        }
    };
    // The establish never reached a first frame (timeout / abort / error): the
    // modal never resolved — finish its stream with the failure verdict and tear
    // it down. The failure reason is also the returned Err, which the caller
    // prints to stderr after rmcup restores the terminal, so it survives the
    // takeover being torn down (posh#195).
    if let Some(mut m) = st.establish.take() {
        m.not_ok("connection not established");
        m.teardown();
    }
    // Restore the outer terminal: the immediate takeover (posh#195) smcup'd at
    // the top of this fn, so rmcup is unconditional — except under an inherited
    // takeover, whose owner restores the terminal (after a fallback it may
    // keep the alt screen for the next attempt). smcup/rmcup live here, not in
    // run/run_over_mux.
    if !inherited {
        write_display_control("rmcup (exit)", &display::close());
    }
    result
}

/// mosh stmclient.cc suspend sequence: restore the outer terminal and the
/// tty driver, stop our process group, and on SIGCONT re-enter raw mode and
/// force a full repaint.
fn suspend(st: &mut ClientState, raw: &RawMode) {
    let _ = util::write_all_retry(STDOUT, &display::close(), 1000);
    raw.restore();
    let _ = util::write_all_retry(STDOUT, b"\r\n\x1b[37;44m[posh is suspended.]\x1b[m\r\n", 1000);
    util::stop_own_pgroup();
    // Execution resumes here after SIGCONT (fg): back onto the alternate
    // screen before the forced repaint below redraws it.
    raw.reapply();
    let _ = util::write_all_retry(STDOUT, &display::open(), 1000);
    st.predict.reset();
    st.initialized = false;
}

/// The first authentic frame: the attach is established. Drop the
/// pre-connect banner and say why an automatic pop brought the viewport here
/// — the RFC 0005 §3.6 notice over the restored session, or its one-line
/// banner when no renderer can draw it.
fn first_frame(st: &mut ClientState, now: u64) {
    if st.notify.message().starts_with("Nothing received") {
        st.notify.set_message("", false, now);
    }
    if let Some(notice) = crate::picker::take_pending_notice() {
        let banner = notice.banner();
        util::log_write("switch", &banner);
        if show_pop_notice(st, &notice) {
            st.pop_notice_banner = Some(banner);
        } else {
            st.notify.set_message(&banner, false, now);
        }
    }
}

/// Raise the must-dismiss pop notice, spawning the renderer if it is not
/// resident yet. False when no renderer can be launched.
fn show_pop_notice(st: &mut ClientState, notice: &crate::picker::PopNotice) -> bool {
    let Some(p) = Palette::summon(&mut st.palette, st.rows, st.cols) else {
        return false;
    };
    p.show_notice(
        &super::palette_view::notice_title(notice),
        super::palette_view::notice_stack(notice),
    );
    st.initialized = false; // repaint to show the overlay
    true
}

/// The mux wire's RTO is 50 ms before the endpoint has an RTT sample, which
/// would flood the endpoint with first-message resends; until a frame is
/// heard the resend waits at least this long (posh#284).
const MUX_PRE_ESTABLISH_RESEND_FLOOR_MS: u64 = 500;

/// `POSH_FAST_ESTABLISH` (posh#284, default on): until the first frame is
/// heard, the first message is resent on the RTO instead of the 3 s
/// heartbeat, and the endpoint sends the first OPEN twice. `0` restores
/// single sends and heartbeat-paced resends.
pub(crate) fn fast_establish_from(value: Option<&str>) -> bool {
    crate::util::parse_default_on_gate(value)
}

/// When the session message is next due: the heartbeat, sooner on the RTO
/// while something is pending, and sooner on the (floored) RTO while the
/// first frame is awaited — the first message carries the size and caps the
/// server needs before it sends anything.
fn session_send_due_at(
    last_send: u64,
    rto: u64,
    pending: bool,
    awaiting_first_frame: bool,
    mux: bool,
) -> u64 {
    let mut due = last_send + HEARTBEAT_INTERVAL;
    if pending {
        due = due.min(last_send + rto);
    }
    if awaiting_first_frame {
        let resend = if mux {
            rto.max(MUX_PRE_ESTABLISH_RESEND_FLOOR_MS)
        } else {
            rto
        };
        due = due.min(last_send + resend);
    }
    due
}

/// How long to wait for the first frame before giving up, in ms (0: no
/// limit). On the mux wire an endpoint that reported `Connected` has its
/// own bound (the OPEN retransmit budget, then a close the front door falls
/// back on), so the viewer adds none and a slow but live link is not
/// abandoned at 15 s for a second ssh (posh#284 finding 2). A bootstrapping
/// or reconnecting endpoint keeps the fixed limit: the foreground fallback
/// can answer an agent prompt that the endpoint cannot (posh#162).
/// `POSH_MUX_FALLBACK_TMOUT=N` restores a fixed N s limit for every mux
/// attach.
fn first_frame_deadline_ms(
    connect_timeout: u64,
    mux_state: Option<crate::remote::mux::MuxConnState>,
    fallback_env: Option<&str>,
) -> u64 {
    use crate::remote::mux::MuxConnState;
    let Some(state) = mux_state else {
        return connect_timeout;
    };
    if let Some(secs) = fallback_env.and_then(|v| v.trim().parse::<u64>().ok()) {
        return secs.saturating_mul(1000);
    }
    if state == MuxConnState::Connected {
        0
    } else {
        connect_timeout
    }
}

/// EOF on the local tty: ask the server to wind down. True only for the
/// first EOF; a hung-up tty keeps reading EOF, and a later one must not
/// send again (posh#283) — the pending shutdown flag is resent on the RTO.
fn stdin_eof(st: &mut ClientState) -> bool {
    let first = !st.shutdown_requested;
    request_shutdown(st);
    first
}

fn request_shutdown(st: &mut ClientState) {
    if !st.shutdown_requested {
        st.shutdown_requested = true;
        st.shutdown_requested_at = now_ms();
        st.flags |= sync::CLIENT_FLAG_SHUTDOWN;
        st.notify
            .set_message("Exiting on user request...", true, now_ms());
    }
}

/// The [`crate::picker::AttachEnd`] to record when an ESTABLISHED mux session
/// channel closes (`Rx::Closed` in `drive_client`), or `None` to record
/// nothing.
///
/// A shell that exits over an M2 session channel sends a `FLAG_SHUTDOWN` frame
/// — setting `shutdown_seen` and carrying its exit status+cause into `st` —
/// and then closes the channel; both are drained in ONE poll turn, so the
/// close's `break 'client` runs before the loop's own note-Ended path. This
/// helper is the note-Ended path for that same-drain case, so it MUST record
/// the shell exit here. posh#194 / FDR 0016: before this it did not — a
/// `shutdown_seen` close was mis-scored `Quit` and then skipped, so a remote
/// shell exiting over mux recorded no end at all, `run()` popped nothing, and
/// the whole viewport exited instead of returning to the session beneath.
fn mux_channel_close_end(
    shutdown_requested: bool,
    shutdown_seen: bool,
    exit_status: i32,
    exit_cause: Option<posh_proto::caps::SessionEnd>,
    payload: &[u8],
) -> Option<crate::picker::AttachEnd> {
    use crate::picker::AttachEnd;
    // Ordered by how we know the close came about: a leave WE asked for pins
    // Quit (never pops); a FLAG_SHUTDOWN frame means the shell exited and the
    // status+cause are already on `st`; a pre-posh#194 bridge instead rides the
    // raw `Tag::Exit` bytes on the close; anything else lost the session. Every
    // close is recorded (the earlier `!shutdown_seen` skip is the bug this
    // fixes) — `run()`'s auto-pop ignores a Quit but acts on Ended / Lost.
    Some(if shutdown_requested {
        AttachEnd::Quit
    } else if shutdown_seen {
        AttachEnd::Ended {
            code: exit_status,
            cause: exit_cause,
        }
    } else if let Some(code) = crate::session::ipc::decode_exit(payload) {
        AttachEnd::Ended { code, cause: None }
    } else {
        let why = String::from_utf8_lossy(payload);
        AttachEnd::Lost(if why.trim().is_empty() {
            "mux channel closed".to_string()
        } else {
            format!("mux channel closed: {}", why.trim())
        })
    })
}

/// Whether the client intercepts the outer terminal's wheel right now (delegates
/// to the shared [`scrollview::wheel_active`]): the inner app has set no mouse
/// mode of its own AND it is on the primary screen. True at a bare prompt —
/// where the wheel drives the scrollback scroll-view (FDR 0005), or the legacy
/// wheel→arrow grab when `POSH_GRAB_MOUSE=on` (posh#50).
fn wheel_active(st: &ClientState) -> bool {
    scrollview::wheel_active(&st.server_term)
}

/// The history half of this viewport's own resize.
fn reset_history_for_own_resize(st: &mut ClientState) {
    // RFC 0002 §4: a width change rewraps the server's ring, so absolute row
    // continuity ends. Drop the accumulated ring, discard the scroll view by
    // virtue of the repaint (FDR 0005: a resize returns to the live view),
    // and stop advertising SCROLLBACK for the resize message so the server
    // restarts appended-row counting afresh.
    // v2 (RFC 0009): expect a fresh epoch — the server, seeing our new size,
    // bumps it; until its ack arrives, in-flight v2 bodies from the
    // superseded row space are discarded (unknown epoch).
    clear_v2_row_space(st, None);
    st.suppress_scrollback_once = true;
}

/// Open a new history row space (RFC 0009 §1.1): `epoch` adopted from the
/// server, or `None` awaiting one after this viewport's own resize. Drops
/// the ring, the scroll view, the count, and the extent and held bodies,
/// which belong to the old row space (§3.1).
fn clear_v2_row_space(st: &mut ClientState, epoch: Option<u8>) {
    st.scrollback.clear();
    st.scroll_offset = 0;
    st.sb2_rows = 0;
    st.sb2_extent = None;
    st.sb2_held.clear();
    st.sb2_epoch = epoch;
}

/// Sets the scroll-view offset via the shared [`scrollview::set_scroll`],
/// clamped to the history view (ring rows, holes and the arriving row). On a
/// real change the shared helper invalidates the scroll memo; here we
/// additionally invalidate the live-render memo (a remote client concern) so
/// the next live render repaints on return to offset 0.
fn set_scroll(st: &mut ClientState, offset: usize) {
    let history_len = scrollview::history_view_len(&st.scrollback, history_arriving(st));
    if scrollview::set_scroll(&mut st.scroll_offset, &mut st.last_scroll_state, history_len, offset) {
        st.last_render_state = (u64::MAX, u64::MAX);
    }
}

/// Applies wheel ticks to the scroll offset via the shared
/// [`scrollview::scroll_by`]: + = up (into history), - = down (toward live).
fn scroll_by(st: &mut ClientState, ticks: i32) {
    let history_len = scrollview::history_view_len(&st.scrollback, history_arriving(st));
    if scrollview::scroll_by(&mut st.scroll_offset, &mut st.last_scroll_state, history_len, ticks) {
        st.last_render_state = (u64::MAX, u64::MAX);
    }
}

/// History rows the server holds that have not reached this viewport yet —
/// the extent's count past `T` (RFC 0009 §3.1, posh#225 Stage 4): held
/// bodies and the gap below them, drawn as one arriving row. Zero without an
/// extent.
fn history_arriving(st: &ClientState) -> u64 {
    st.sb2_extent.map_or(0, |x| x.avail_rows.saturating_sub(st.sb2_rows))
}

/// Whether local echo is safe to show right now: the remote PTY is echoing
/// (server-reported FLAG_ECHO) and the primary screen is active (not a
/// full-screen app). The optimistic model uses this (via `set_echo_safe`) to
/// suppress echo for passwords and TUIs; other models ignore it.
fn optimistic_echo_on(st: &ClientState) -> bool {
    st.echo_on && !st.server_term.is_alt_screen()
}

/// Whether the safety gate lets the active model's predictions reach the
/// screen this compose (RFC 0007 §5.1). Normally that is [`optimistic_echo_on`]:
/// echo on AND the primary screen, so a password prompt or a full-screen app
/// suppresses every model. The `always` model is the deliberate exception —
/// its whole contract is "paint every keystroke immediately, correct on the
/// next server frame, no delay" — so it bypasses the gate entirely, predicting
/// in full-screen apps AND at password prompts. The transient password glyph
/// is a self-inflicted, retroactively-corrected leak the `always` selection
/// accepts by name; every other model keeps the universal gate.
fn render_gate_open(st: &ClientState) -> bool {
    st.predict_model == PredictionModel::Always || optimistic_echo_on(st)
}

// The wheel-intercept `MouseFilter` (with its `FilterOut` and `MAX_MOUSE_SEQ`)
// now lives in `remote::scrollview` so the local session frame client shares one
// implementation; it is imported at the module top and stored in
// `ClientState::mouse_filter`.

/// Feeds user bytes through the Ctrl-^ quit-sequence state machine, the
/// prediction engine, and into the reliable input stream. Returns true when
/// anything needs sending. `key_at` is when the bytes were read; if any of
/// them reach the predictor it becomes the start of this iteration's
/// time-to-paint sample.
fn process_user_input(st: &mut ClientState, buf: &[u8], key_at: Instant) -> bool {
    let now = now_ms();
    let mut dirty = false;

    // Live stray-input latch (observational, posh#195-adjacent): a terminal query
    // RESPONSE (DA/CPR/kitty/OSC-11) in the raw bytes we're about to forward is a
    // stray reply that leaked in as if typed, not real input. Detect + log once;
    // this NEVER alters the bytes (they still forward as-is).
    st.stats.check_stray_input(buf);

    // Viewport recording (posh#197): the raw keystrokes as read (before mouse
    // filtering and palette routing), so the recording says which key caused
    // which frame.
    if let Some(rec) = st.record.as_mut() {
        rec.input(buf);
    }

    // Dismiss the sticky wedge banner (#wedge) on the user's next keystroke: they
    // have seen it, and typing is also the action that tends to break the stall.
    // Gated on the message so it only clears our own banner, not another notice.
    if !buf.is_empty() && st.notify.message() == WEDGE_BANNER {
        st.notify.set_message("", false, now);
    }

    // While the palette overlay is up, the renderer owns the keyboard: forward
    // raw keystrokes to it and send nothing to the session. It reports the
    // selection/cancel over the control channel (handled in the poll loop).
    if let Some(p) = st.palette.as_ref().filter(|p| p.is_open()) {
        p.forward_input(buf);
        return false;
    }

    // Input-latency baseline (perf): the outbox offset before this read's
    // keystrokes, so the bytes queued below can be timestamped and their
    // keystroke→consumed round-trip measured when the server acks them.
    let outbox_start = st.outbox.end_offset();

    // posh#131: collapse a kitty-CSI-u palette key (`\x1b[54;5u` / `:1u`) to raw
    // `0x1e` before the wheel filter and the byte loop, so Ctrl-^ opens the
    // palette under kitty keyboard mode (over roaming the client terminal enters
    // kitty mode via the frame mirror, so the key arrives as CSI-u, not `0x1e`).
    // Raw `0x1e` and every non-palette CSI pass through untouched; the carry
    // reassembles a CSI-u torn across reads. Placed BEFORE the mouse filter
    // because that filter forwards a non-mouse CSI scattered (flushes `\x1b[`,
    // reprocesses the rest — scrollview.rs), which would hide the key from the
    // byte loop. This runs after the open-palette guard above, so CSI-u typed
    // INTO an open palette (navigation, not a summon) is forwarded raw, unaltered.
    let normalized = st.palette_keys.feed(buf);
    let buf: &[u8] = &normalized;

    // When we are intercepting the wheel (bare prompt, primary screen), run
    // input through the mouse filter before the byte loop. The wheel drives the
    // scrollback scroll-view by default, or the legacy wheel→arrow grab when
    // POSH_GRAB_MOUSE=on; other mouse events are dropped. The filter's
    // persistent state reassembles sequences split across reads (posh#52).
    let grabbed;
    let buf: &[u8] = if wheel_active(st) {
        let app_cursor_keys = st.server_term.app_cursor_keys();
        let scroll_mode = st.grab_mouse != GrabMouse::On;
        let out = st.mouse_filter.feed(buf, app_cursor_keys, scroll_mode);
        if out.wheel != 0 {
            scroll_by(st, out.wheel); // local view change; no network send
        }
        grabbed = out.bytes;
        &grabbed
    } else {
        // Not intercepting. If the filter holds a partial from when interception
        // was last active (the app enabled its own mouse mode mid-sequence,
        // flipping it off between reads), hand those bytes back and prepend them
        // so the app — which now wants mouse events — receives the complete
        // sequence, rather than us dropping the prefix and leaking the tail.
        let pending = st.mouse_filter.take_pending();
        if pending.is_empty() {
            buf
        } else {
            let mut joined = pending;
            joined.extend_from_slice(buf);
            grabbed = joined;
            &grabbed
        }
    };

    // Any keystroke while scrolled returns to the live view (FDR 0005), then is
    // forwarded normally below — you are about to type at the prompt.
    let was_scrolled = !buf.is_empty() && st.scroll_offset > 0;
    if was_scrolled {
        set_scroll(st, 0);
    }
    // While scrolled, `last_drawn` holds the SCROLL VIEW, and the scroll
    // compose path never culls while acks advance — so the first keystroke
    // after scrollback must predict against an authoritative live snapshot,
    // not the history rows: culling against the scroll view judges acked
    // predictions "contradicted" (chain wipe, a bumped mispredict gauge) and
    // seeds the next prediction from the scroll view's cursor.
    let live_fb = was_scrolled.then(|| Snapshot::from_term(&st.server_term));

    // Don't predict for bulk pastes.
    let paste = buf.len() > 100;
    if paste {
        st.predict.reset();
    }

    // Optimistic echo is gated on the remote PTY echoing and the primary screen
    // being active (FDR 0006): tell the predictor whether echo is safe so the
    // optimistic model suppresses (passwords / full-screen apps). Other models
    // ignore this. The compose path re-asserts the same gate before rendering.
    st.predict.set_echo_safe(optimistic_echo_on(st));

    // Time-to-paint (FDR 0006): the predictor's share of this read, summed
    // over every byte it is fed, and whether it was fed at all — a paste or
    // a palette-only read arms no sample.
    let mut predict_us = 0u64;
    let mut predicted = false;
    let push = |st: &mut ClientState, predict_us: &mut u64, predicted: &mut bool, byte: u8| {
        if !paste {
            let t = Instant::now();
            st.predict.set_frame_sent(st.outbox.end_offset());
            let fb = live_fb.as_ref().unwrap_or(&st.last_drawn);
            st.predict.on_user_byte(byte, fb, now);
            *predict_us += t.elapsed().as_micros() as u64;
            *predicted = true;
        }
        st.outbox.push(&[byte]);
    };

    for &byte in buf {
        if st.quit_pending {
            // Degraded escape prefix: only entered when the palette could not
            // open, so Ctrl-^ . still quits (the rest pass through literally).
            st.quit_pending = false;
            match byte {
                b'.' => {
                    request_shutdown(st);
                    dirty = true;
                    continue;
                }
                ESCAPE_KEY | ESCAPE_PASS_KEY => {
                    // Ctrl-^ twice (or Ctrl-^ ^) sends a literal Ctrl-^.
                    push(st, &mut predict_us, &mut predicted, ESCAPE_KEY);
                }
                other => {
                    // Anything else is sent literally, escape key included.
                    push(st, &mut predict_us, &mut predicted, ESCAPE_KEY);
                    push(st, &mut predict_us, &mut predicted, other);
                }
            }
            if st.notify.message() == PALETTE_FALLBACK_HELP {
                st.notify.set_message("", false, now);
            }
            dirty = true;
            continue;
        }

        if byte == ESCAPE_KEY {
            // Ctrl-^ opens the command palette directly (it is the escape menu:
            // echo, logging, shell-out, suspend, quit all live there). If the
            // renderer can't be spawned, fall back to the emergency-quit prefix.
            if open_palette(st) {
                dirty = true;
            } else {
                st.quit_pending = true;
                st.notify.set_message(PALETTE_FALLBACK_HELP, true, now);
            }
            continue;
        }

        if byte == 0x0c {
            // Ctrl-L: ask for a full repaint of the outer terminal.
            st.initialized = false;
        }

        push(st, &mut predict_us, &mut predicted, byte);
        dirty = true;
    }
    if predicted {
        st.paint_pending = Some(PaintPending { key_at, predict_us });
    }
    // If this read queued input, timestamp the resulting outbox offset for the
    // input-latency gauge (drained in process_frame when input_ack covers it).
    if st.stats.enabled() {
        let end = st.outbox.end_offset();
        if end > outbox_start {
            st.input_sent.push_back((end, now));
            if st.input_sent.len() > 256 {
                st.input_sent.pop_front(); // bound a stalled link's backlog
            }
        }
    }
    dirty
}

/// Applies one inbound `agent`-channel instruction (RFC 0011 §5): the mux
/// turns it into records for the local-agent proxy, the proxy's FAIL replies
/// queue back onto the channel, and any classified requests surface through
/// the same use-notice the capability path feeds.
fn handle_agent_instruction(
    st: &mut ClientState,
    chan: crate::remote::channel::ChannelId,
    payload: &[u8],
) {
    st.last_heard = now_ms();
    let Some(mux) = st.agent_mux.as_mut() else {
        // Forwarding is off this connection: nothing dials the local agent,
        // and with no mux there is no channel state to answer from. The
        // server's own serviceability machinery fails the consumer.
        return;
    };
    let recs = mux.on_instruction(chan, payload);
    let mut ops = Vec::new();
    if let Some(proxy) = st.agent.as_mut() {
        let replies = proxy.apply_records(&recs);
        ops.extend(proxy.take_ops());
        mux.queue_records(&replies);
    }
    surface_agent_ops(st, ops);
}

/// Surfaces classified agent requests (FDR 0004 #96) through the notice.
/// One batch can carry several requests and `set_message` REPLACES the
/// banner, so order by ascending significance — a signature is never
/// overwritten by a routine listing that arrived after it in the same batch.
fn surface_agent_ops(st: &mut ClientState, mut ops: Vec<crate::remote::agent::AgentOp>) {
    ops.sort_by_key(|op| match op {
        crate::remote::agent::AgentOp::ListKeys => 0,
        crate::remote::agent::AgentOp::Sign => 2,
        // Mutations, extensions, and unnamed types: between the two.
        _ => 1,
    });
    for op in ops {
        if let Some(notice) = st.agent_notice.as_mut() {
            if let Some(msg) = notice.on_request(op, now_ms()) {
                st.notify.set_message(&msg, false, now_ms());
            }
        }
    }
}

/// Consumes the server's agent-forwarding caps from a frame (FDR 0004): latch
/// AGENT_FORWARD, feed AGENT_DATA chunks through the stream into the local-agent
/// proxy (any FAIL replies the proxy produces — unreachable agent, channel cap
/// — go back onto our outbound stream), and drain our outbox on AGENT_ACK. A
/// decoder error means the authenticated stream is corrupt; drop the proxy.
/// BASELINE ONLY: ids 6/7/8 are retired on enveloped connections (RFC 0011
/// §7) — agent traffic arrives on its own channels there, and a conforming
/// peer never sends the retired entries.
fn consume_agent_caps(st: &mut ClientState, frame: &ServerFrame) {
    if st.agent.is_none() || st.enveloped {
        return;
    }
    if caps::find(&frame.caps, caps::CAP_AGENT_FORWARD).is_some() {
        st.agent_seen = true;
    }
    let mut decode_failed = false;
    // What the remote actually ASKED the agent to do — the event the notice
    // (#96) reports. Deliberately not the channel OPEN: an open carries no
    // intent, so notifying on it reported agent use for channels that never
    // carried a request at all (posh#147).
    let mut ops: Vec<crate::remote::agent::AgentOp> = Vec::new();
    for cap in caps::find_all(&frame.caps, caps::CAP_AGENT_DATA) {
        let Ok((offset, bytes)) = caps::decode_agent_data(&cap.payload) else {
            decode_failed = true;
            break;
        };
        match st.agent_stream.recv(offset, bytes) {
            Ok(records) => {
                // The proxy borrow is scoped tight so the notice below can
                // touch other ClientState fields.
                let proxy = st.agent.as_mut().unwrap();
                let replies = proxy.apply_records(&records);
                ops.extend(proxy.take_ops());
                for reply in replies {
                    st.agent_stream.send(&reply);
                }
            }
            Err(_) => {
                decode_failed = true;
                break;
            }
        }
    }
    if let Some(cap) = caps::find(&frame.caps, caps::CAP_AGENT_ACK) {
        if let Ok(upto) = caps::decode_agent_ack(&cap.payload) {
            st.agent_stream.ack(upto);
        }
    }
    // Surface the agent-use notice (FDR 0004; #96) per classified request — but
    // not when the stream just went corrupt (we're tearing down). A signature is
    // always announced; key listings stay rate-limited.
    if !decode_failed {
        surface_agent_ops(st, ops);
    }
    if decode_failed {
        st.agent = None;
        st.agent_seen = false;
    }
}

/// Handles one decoded server frame: acks, prediction bookkeeping, and
/// state application. Returns true when an ack should go out.
fn process_frame(st: &mut ClientState, frame: &ServerFrame) -> bool {
    let now = now_ms();
    // Transport-liveness (#false-disconnect): fold the gap since the previous
    // decoded frame into the max/late-gap gauges before the per-kind counters,
    // so the connection-health view can distinguish a false-disconnect (a long
    // arrival gap tripped the banner on a healthy link) from a genuinely dead
    // peer. Uses the same clock the "Last contact" banner reads (`server_heard`
    // below), so the counted gaps line up with the banner's own decision.
    st.stats.record_frame_arrival(now);
    // Classify every received frame by wire body (includes retransmissions and
    // duplicates — that is what arrived on the link).
    match &frame.body {
        FrameBody::Full(_) => st.stats.record_frame_full(),
        // A Morph body is the incremental analog of a Diff (a delta against the
        // acked base), so it shares the Diff economics counter (#15).
        FrameBody::Diff { .. } | FrameBody::Morph { .. } => st.stats.record_frame_diff(),
        FrameBody::Empty => st.stats.record_frame_empty(),
        // Scrollback bodies carry no visible-screen change, so they stay out of
        // the Full/Diff/Empty economics — but are counted separately (#wedge) so
        // a scrollback storm/reset is not invisible.
        FrameBody::Scrollback { .. } | FrameBody::Scrollback2 { .. } => {
            st.stats.record_frame_scrollback()
        }
    }
    st.notify.server_heard(now);
    st.outbox.ack(frame.input_ack);
    // Input latency (perf): the server has now consumed input up to input_ack,
    // so record the keystroke→consumed round-trip for any pending entries it
    // covers (the deque is offset-ordered, so drain from the front).
    while let Some(&(offset, queued)) = st.input_sent.front() {
        if offset > frame.input_ack {
            break;
        }
        st.input_sent.pop_front();
        st.stats.record_input_ms(now.saturating_sub(queued));
    }
    st.predict
        .on_server_frame(frame.input_ack, frame.echo_ack, st.wire.send_interval());
    // Slow-link escalation (FDR 0006 A/B): the default adaptive model hands
    // over to optimistic once the SRTT has held past the threshold, and
    // back when the link recovers. Banners name the switch as automatic.
    // Only a MEASURED srtt counts — the estimator's 1000 ms pre-sample
    // placeholder would otherwise escalate every fresh connection.
    let escalate_to = st
        .wire
        .srtt_measured()
        .then(|| st.echo_escalation.tick(st.wire.srtt(), now))
        .flatten();
    if let Some(next) = escalate_to {
        let why = if next == PredictionModel::Optimistic {
            "slow link"
        } else {
            "link recovered"
        };
        // The A/B record: apply_echo_model REBUILDS the predictor, so the
        // outgoing model's outcome gauges vanish with it — write them out
        // first, or a session that escalated and later recovered ends with
        // only its last stretch on the books (FDR 0006's promotion data).
        util::log_write(
            "echo",
            &format!(
                "auto {why}: {} -> {} (srtt {:.0}ms); outgoing stats:\n{}",
                st.predict_model.name(),
                next.name(),
                st.wire.srtt(),
                predict_debug_summary(st),
            ),
        );
        apply_echo_model(st, next, now);
        if !st.notify.message_is_sticky() {
            st.notify
                .set_message(&format!("echo: {} (auto: {why})", next.name()), false, now);
        }
    }
    // Remote PTY echo state for the optimistic-echo gate (FDR 0006).
    st.echo_on = frame.flags & sync::FLAG_ECHO != 0;
    // Server debug-logging state for the palette's "Server debug logging" label (#3).
    st.server_log_on = frame.flags & sync::FLAG_SERVER_LOG != 0;
    // Organic wedge watchdog (#wedge): the server sets FLAG_WEDGE for the life of
    // an auto-capture episode. Edge-triggered — raise the sticky banner once when
    // it first appears; reset the latch when it clears so a later episode
    // re-raises. The banner itself persists (sticky) until a keystroke dismisses
    // it, so a fast self-recovery doesn't rob the user of the notice.
    let wedge_now = frame.flags & sync::FLAG_WEDGE != 0;
    if wedge_now && !st.wedge_seen {
        st.wedge_seen = true;
        st.notify.set_message(WEDGE_BANNER, true, now);
    } else if !wedge_now && st.wedge_seen {
        st.wedge_seen = false;
    }
    // Server transport-state piggyback (#6): record the latest report when present
    // (only after we advertised CAP_DIAG). Keep the prior value on a malformed or
    // absent payload — the dump shows the most recent good report.
    // RFC 0013: the released id carries the same payload; either updates the
    // cached report + its age stamp.
    if let Some(cap) = caps::find(&frame.caps, caps::CAP_DIAG)
        .or_else(|| caps::find(&frame.caps, caps::CAP_SERVER_STATE))
    {
        if let Ok(d) = caps::decode_server_diag(&cap.payload) {
            st.last_server_diag = Some(d);
            st.last_server_diag_at = now_ms();
        }
    }
    // RFC 0013 §1: the identity, held once delivered (the request stops
    // riding our messages the moment this is Some).
    if let Some(cap) = caps::find(&frame.caps, caps::CAP_SERVER_IDENT) {
        if let Ok(ident) = caps::decode_server_ident(&cap.payload) {
            st.server_ident = Some(ident);
        }
    }
    // RFC 0013 §5.2: the session's activity label, held once delivered
    // (refreshed only when the far end sees it change).
    if let Some(cap) = caps::find(&frame.caps, caps::CAP_SESSION_ACTIVITY) {
        if let Ok(activity) = caps::decode_session_activity(&cap.payload) {
            crate::picker::set_current_activity(&activity.label());
            st.session_activity = Some(activity);
        }
    }
    // The session's kind (id 20), sent once beside the first activity entry;
    // the FDR 0016 stack reads it through the picker's current target.
    if let Some(cap) = caps::find(&frame.caps, caps::CAP_SESSION_KIND) {
        if let Some(kind) = caps::decode_session_kind(&cap.payload) {
            st.session_kind = kind;
            crate::picker::set_current_kind(kind);
        }
    }
    if caps::find(&frame.caps, caps::CAP_PUSH_CMD).is_some() {
        st.push_offered = true;
    }
    // Scrollback stream v2 (RFC 0009 §1): adopt the server's epoch from its
    // SCROLLBACK2 ack. A change (or a first ack, or the ack after our local
    // resize cleared `sb2_epoch`) opens a fresh epoch: clear the ring and zero
    // the cumulative count — the server counts row 0 from the epoch start.
    if let Some(cap) = caps::find(&frame.caps, caps::CAP_SCROLLBACK2) {
        if let Ok(epoch) = caps::decode_scrollback2_ack(&cap.payload) {
            if st.sb2_epoch != Some(epoch) {
                clear_v2_row_space(st, Some(epoch));
            }
        }
    }
    // RFC 0009 §3.1 (posh#225 Stage 4): the server's extent — how many rows
    // it holds and the floor below which it will never resend. Adopted only
    // for the epoch just settled above, and only forward (a reordered older
    // frame cannot lower it); a floor past `T` settles the gap.
    if let Some(x) = caps::find(&frame.caps, caps::CAP_SCROLLBACK2_EXTENT)
        .and_then(|c| caps::decode_scrollback2_extent(&c.payload))
        .filter(|x| st.sb2_epoch == Some(x.epoch))
    {
        // Marked before adopting: a raised extent can add the arriving row.
        let mark = history_mark(st);
        st.sb2_extent.get_or_insert(x).merge(&x);
        settle_history(st);
        keep_history_anchor(st, mark);
    }
    // The escape-to-shell overlay is up (FDR 0008): the request was honored, so
    // drop the "opening shell…" notice (the request flag is already one-shot).
    if frame.flags & sync::FLAG_OVERLAY != 0 && st.notify.message() == OPENING_SHELL {
        st.notify.set_message("", false, now);
    }
    if frame.flags & sync::FLAG_SHUTDOWN != 0 {
        st.shutdown_seen = true;
        // EXIT_STATUS rides the shutdown frame's capability table; the
        // server only sends it because we advertised it (RFC 0001 §3).
        if let Some(cap) = caps::find(&frame.caps, caps::CAP_EXIT_STATUS) {
            if let Some(&code) = cap.payload.first() {
                st.exit_status = code as i32;
            }
        }
        // EXIT_CAUSE (posh#194): why, when the far end knew.
        if let Some(cap) = caps::find(&frame.caps, caps::CAP_EXIT_CAUSE) {
            st.exit_cause = caps::decode_exit_cause(&cap.payload);
        }
    }
    // Evolved-predictor remote metrics (RFC 0007 §3): the server attaches
    // CAP_METRICS only because we advertised it (a GP species is active).
    if let Some(cap) = caps::find(&frame.caps, caps::CAP_METRICS) {
        if let Some(fields) = caps::decode_metrics(&cap.payload) {
            st.remote_metrics = fields;
        }
    }
    consume_agent_caps(st, frame);
    apply_frame(st, frame)
}

/// Applies a frame to the local terminal model. Frames reconstruct complete
/// screen state, so application is: fresh Terminal, then feed the dump_vt
/// stream. Returns true when the frame advanced (or repeated) server state
/// and an ack should go out.
/// Clear the apply-stall forensic latch once the client makes forward progress,
/// so a later wedge episode captures a fresh bundle and a manual/SIGUSR2 capture
/// after recovery does not write a stale one.
fn clear_reack(st: &mut ClientState) {
    st.last_reack = None;
    st.forensic_captured = false;
}

/// RFC 0009 §3/§3.1: append a v2 body of the current epoch that is not
/// fully covered. A jump past `T` with no extent seen is accepted as lost
/// (labelled not received); with an extent, rows below its floor are lost
/// (`settle_history`) and a body still past `T` is held for the resend.
/// `process_frame` adopts the frame's extent (and settles) before applying
/// its body, so whenever `sb2_extent` is `Some`, `T >= evicted_upto` and a
/// body that reaches the hold branch is above the floor.
fn apply_scrollback2_rows(st: &mut ClientState, row_offset: u64, rows: &[Vec<u8>]) {
    if row_offset > st.sb2_rows && st.sb2_extent.is_some() {
        // Past the bound the body is dropped: the go-back-N resend from our
        // ack (which stays at the gap) sends it again.
        st.sb2_held.hold(row_offset, rows);
    } else {
        if row_offset > st.sb2_rows {
            st.scrollback.mark_not_received(row_offset - st.sb2_rows);
            st.sb2_rows = row_offset;
        }
        if let Some(skip) = claim_scrollback2_tail(st, row_offset, rows.len()) {
            st.scrollback.append(&rows[skip..]);
        }
    }
    settle_history(st);
}

/// For a body of `len` rows at `row_offset <= T`: where its part past `T`
/// begins (an index into the body), advancing `T` to its end — or `None`
/// when `T` already covers it. Partial overlap is routine — the session
/// daemon resends from a lagging ack (posh#225 Stage 3) — so the rows below
/// `T`, which this viewport holds (or labelled not received), are skipped.
/// The caller appends `body[skip..]`.
fn claim_scrollback2_tail(st: &mut ClientState, row_offset: u64, len: usize) -> Option<usize> {
    let end = row_offset + len as u64;
    if end <= st.sb2_rows {
        return None;
    }
    let skip = (st.sb2_rows - row_offset) as usize;
    st.sb2_rows = end;
    Some(skip)
}

/// Advance `T` over what is held from it and over what can no longer
/// arrive: a gap below the extent's floor (up to the first held body) is
/// not received. Stops at a gap the server can still fill (RFC 0009 §3.1).
fn settle_history(st: &mut ClientState) {
    loop {
        if let Some((off, rows)) = st.sb2_held.take_reachable(st.sb2_rows) {
            // The held body is owned: move its tail into the ring.
            if let Some(skip) = claim_scrollback2_tail(st, off, rows.len()) {
                st.scrollback.append_owned(rows.into_iter().skip(skip));
            }
            continue;
        }
        let floor = st.sb2_extent.map_or(0, |x| x.evicted_upto);
        let gone_to = st.sb2_held.first_offset().map_or(floor, |o| o.min(floor));
        if gone_to <= st.sb2_rows {
            return;
        }
        st.scrollback.mark_not_received(gone_to - st.sb2_rows);
        st.sb2_rows = gone_to;
    }
}

/// Where the history tail stands, for [`keep_history_anchor`], in view rows
/// (the unit the offset counts): view rows ever added — monotonic across
/// eviction, which happens at the far top — plus the arriving row while it
/// is drawn.
fn history_mark(st: &ClientState) -> u64 {
    st.scrollback.view_total() + u64::from(history_arriving(st) > 0)
}

/// While scrolled, keep the window on the rows it shows: rows and holes join
/// the history at the tail and the arriving row comes and goes there, so the
/// offset moves by the signed change since `mark` — never below 1 while
/// scrolled (offset 0 means live).
fn keep_history_anchor(st: &mut ClientState, mark: u64) {
    let delta = history_mark(st) as i64 - mark as i64;
    if st.scroll_offset > 0 && delta != 0 {
        let offset = (st.scroll_offset as i64 + delta).max(1) as usize;
        set_scroll(st, offset);
    }
}

fn apply_frame(st: &mut ClientState, frame: &ServerFrame) -> bool {
    // Apply-path instrumentation (#wedge): record the visible/scrollback frame
    // at the gate so a frozen client self-reports which frame it is rejecting.
    // Empty heartbeats carry no visible body and are skipped to keep the signal
    // clean (and to keep `last_rx` pointing at the last real frame).
    match &frame.body {
        FrameBody::Empty => {}
        FrameBody::Full(_) => {
            st.stats
                .record_apply_rx(frame.frame_num, frame.frame_num, FrameKind::Full)
        }
        FrameBody::Diff { base, .. } => {
            st.stats.record_apply_rx(frame.frame_num, *base, FrameKind::Diff)
        }
        FrameBody::Morph { base, .. } => {
            st.stats.record_apply_rx(frame.frame_num, *base, FrameKind::Morph)
        }
        FrameBody::Scrollback { base, .. } => {
            st.stats
                .record_apply_rx(frame.frame_num, *base, FrameKind::Scrollback)
        }
        FrameBody::Scrollback2 { row_offset, .. } => {
            st.stats
                .record_apply_rx(frame.frame_num, *row_offset, FrameKind::Scrollback)
        }
    }
    // Scrollback stream v2 (RFC 0009 §3): handled BEFORE the stale gate — its
    // carrying frame_num is a diagnostic annotation, never state, and this
    // body MUST NOT touch applied_num (the whole point of the separation: no
    // scrollback traffic can launder or stale the visible baseline).
    if let FrameBody::Scrollback2 {
        epoch,
        row_offset,
        rows,
    } = &frame.body
    {
        // Wrong or unknown epoch (pre-first-ack, mid-resize): a stale in-flight
        // body from a superseded row space — discard, never append.
        if st.sb2_epoch != Some(*epoch) {
            st.stats.record_apply_stale();
            return true;
        }
        let end = *row_offset + rows.len() as u64;
        if end <= st.sb2_rows {
            st.stats.record_apply_dup();
            return true; // fully covered retransmission
        }
        let mark = history_mark(st);
        apply_scrollback2_rows(st, *row_offset, rows);
        keep_history_anchor(st, mark);
        st.stats.record_apply_advanced();
        return true;
    }
    if frame.frame_num < st.applied_num {
        st.stats.record_apply_stale();
        // #wedge / mux-reattach diagnosis: a stale DIFF/EMPTY is a benign
        // retransmission, but a stale FULL is pathological — a healthy server
        // sends a Full only to (re)establish the base, so dropping it wedges
        // the client permanently. This is the signature of the mux-reconnect
        // frame-discontinuity: a fresh remote endpoint reattaches and its
        // session daemon's Full restarts at a low frame_num the client has
        // already passed (frame_offset not carried across the reconnect).
        // Loud because it names the exact numbers a real disconnect needs.
        if matches!(frame.body, FrameBody::Full(_)) && util::log_active() {
            util::log_write(
                "wedge",
                &format!(
                    "STALE FULL dropped: frame_num={} < applied_num={} \
                     (mux-reattach frame discontinuity? the reattach base restarted \
                     below our applied state) body_len={}",
                    frame.frame_num,
                    st.applied_num,
                    match &frame.body {
                        FrameBody::Full(b) => b.len(),
                        _ => 0,
                    },
                ),
            );
        }
        return true; // stale retransmission: re-ack our newer state
    }
    // Scrollback growth (RFC 0002 §3): append rows to the local ring without
    // disturbing the visible model. `base` is the frame the growth was
    // measured from; we apply only when we are exactly at it, so a
    // retransmitted or superseding body never double-appends. The visible
    // `applied_data` is unchanged by a scrollback frame and stays valid as
    // the base for a later `Diff` that builds on this frame number.
    if let FrameBody::Scrollback { base, rows } = &frame.body {
        if frame.frame_num == st.applied_num {
            st.stats.record_apply_dup();
            return true; // duplicate retransmission: re-ack, don't reapply
        }
        if *base != st.applied_num {
            st.stats.record_apply_basemis();
            return true; // growth against a state we are not at; re-ack
        }
        let grew = rows.len();
        st.scrollback.append(rows);
        if st.scroll_offset > 0 {
            // Keep the frozen viewport anchored on the same content as new rows
            // arrive (FDR 0005: output accumulates but does not yank to bottom).
            set_scroll(st, st.scroll_offset + grew);
        }
        st.applied_num = frame.frame_num;
        st.stats.record_apply_advanced();
        clear_reack(st);
        return true;
    }
    // Base-anchored bodies (Diff, Morph) apply only when we are exactly at
    // their base; otherwise re-ack our (stale) state and let the server fall
    // back to a Full keyframe once it sees the ack. Same base-mismatch rule
    // for both, so a lost frame is handled identically whichever codec is in
    // use (#15).
    // posh#189: a Diff anchored at a base BEHIND applied_num that we still
    // hold applies against that retained dump (`Some`); otherwise the body
    // applies against `applied_data` as before.
    let mut retained_base: Option<Vec<u8>> = None;
    match &frame.body {
        FrameBody::Empty => return false,
        FrameBody::Diff { base, base_sum, .. } | FrameBody::Morph { base, base_sum, .. } => {
            if *base != st.applied_num {
                // Retained-base apply (posh#189): a lossy server anchors every
                // unacked frame at the last ACKED one, so under output faster
                // than a round trip the next Diff's base is behind us. The
                // server's diff from that base still yields its current
                // screen, so applying it against the dump we kept for that
                // frame is exact — and spares the RESYNC + Full per burst.
                // Diff only: a Morph base is a rendered snapshot, not bytes.
                let held = matches!(frame.body, FrameBody::Diff { .. })
                    && *base < st.applied_num
                    && st.base_history_on;
                let dump = held
                    .then(|| st.base_history.iter().rev().find(|(n, _)| n == base))
                    .flatten()
                    .map(|(_, d)| d.clone());
                match dump {
                    Some(d) => {
                        st.stats.record_apply_base_history();
                        retained_base = Some(d);
                    }
                    None => {
                        st.stats.record_apply_basemis();
                        // #95 recovery: a base BEHIND our applied_num that we no
                        // longer hold — our visible baseline is stale, and the
                        // plain re-ack reports an applied_num we do not truly
                        // hold, so the server never falls back to a Full. That
                        // desync self-heals via neither reack nor base_sum, so
                        // actively request a resync. (base > applied_num is the
                        // benign we-are-behind case a retransmit resolves, so
                        // it keeps the passive re-ack.)
                        if *base < st.applied_num {
                            st.flags |= sync::CLIENT_FLAG_RESYNC;
                        }
                        return true;
                    }
                }
            }
            // RFC 0006: the base NUMBER matches (or is retained); when the
            // server stamped a base checksum (CAP_BASE_SUM, Diff only) verify
            // the base CONTENT too. A mismatch means our base diverged from the
            // server's diff base -- applying would short-base wedge or silently
            // corrupt (#94) -- so re-ack and request a Full keyframe instead.
            // (Morph base_sum is always None, so this is inert there.)
            if let Some(sum) = base_sum {
                let base_bytes = retained_base.as_deref().unwrap_or(&st.applied_data);
                if sync::base_checksum(base_bytes) != *sum {
                    st.stats.record_apply_base_sum_mismatch();
                    st.flags |= sync::CLIENT_FLAG_RESYNC;
                    return true;
                }
            }
        }
        FrameBody::Full(_) => {}
        // Handled above (returns early); listed so the match stays total.
        FrameBody::Scrollback { .. } | FrameBody::Scrollback2 { .. } => {
            unreachable!("scrollback handled above")
        }
    }
    if frame.frame_num == st.applied_num {
        st.stats.record_apply_dup();
        return true; // duplicate retransmission: re-ack, don't reapply
    }
    // Route the body through the selected codec's applier. Time the apply —
    // the client-side mirror of the server's dump_vt_us. For DumpDiff this is
    // the full-dump reparse (the suspected hot spot); for MorphDelta it is the
    // forward `process(escapes)` on the existing model (the optimization).
    let apply_timer = st.stats.instrument().then(Instant::now);
    let outcome = match retained_base.as_deref() {
        Some(base) => st.applier.apply(st.rows, st.cols, base, &mut st.server_term, &frame.body),
        None => st.applier.apply(
            st.rows,
            st.cols,
            &st.applied_data,
            &mut st.server_term,
            &frame.body,
        ),
    };
    if let Some(t) = apply_timer {
        st.stats.record_apply_us(t.elapsed().as_micros() as u64);
    }
    match outcome {
        ApplyOutcome::Advanced { dump } => {
            st.applied_num = frame.frame_num;
            remember_base(st, frame.frame_num, &dump);
            st.applied_data = dump;
            st.stats.record_apply_advanced();
            // The manual "Reset & resync" (CLIENT_FLAG_RESYNC) forces a Full
            // keyframe; once that Full applies and advances us, the recovery is
            // complete, so drop the sticky "resyncing…" notice (#93). Mirrors
            // the one-shot "opening shell…" drop above. Only a Full resolves a
            // resync — a Diff/Morph advancing does not.
            if matches!(frame.body, FrameBody::Full(_))
                && st.notify.message() == "resyncing\u{2026}"
            {
                st.notify.set_message("", false, now_ms());
            }
            clear_reack(st);
            true
        }
        // MorphDelta advanced the model in place without re-dumping it (#15).
        // applied_data stays at the last Full keyframe's dump; a Morph session
        // never sends a Diff body that would read it.
        ApplyOutcome::AdvancedNoDump => {
            st.applied_num = frame.frame_num;
            st.stats.record_apply_advanced();
            clear_reack(st);
            true
        }
        // Undecodable diff against a matching-base frame: re-ack and wait for a
        // Full keyframe, model untouched. This is the #90 apply-stall; stash the
        // rejected body and capture a forensic bundle once per episode so the
        // divergent base can be analysed offline (the divergence origin is not
        // unit-reproducible -- it needs the live bytes).
        ApplyOutcome::ReackAndWait => {
            st.stats.record_apply_reack();
            let captured = match &frame.body {
                FrameBody::Diff { base, diff, .. } => Some((*base, FrameKind::Diff, diff.clone())),
                FrameBody::Morph { base, escapes, .. } => {
                    Some((*base, FrameKind::Morph, escapes.clone()))
                }
                _ => None,
            };
            if let Some((base, kind, bytes)) = captured {
                st.last_reack = Some((frame.frame_num, base, kind, bytes));
                if !st.forensic_captured {
                    st.forensic_captured = true;
                    if let Some(reack) = st.last_reack.as_ref() {
                        let _ = diag::capture_forensics(st.applied_num, &st.applied_data, reack);
                    }
                }
            }
            // Auto-escalate (#90): an undecodable diff against a matching-base
            // frame never self-heals -- the server keeps rebuilding the same
            // diff against a base the client cannot reconstruct. Actively
            // request a Full keyframe instead of passively waiting for one that
            // never comes. One-shot flag (cleared on send); it coalesces across
            // the retransmit storm and rides the next ack, so the manual "Reset
            // & resync" command is no longer the only way out of an apply-stall.
            st.flags |= sync::CLIENT_FLAG_RESYNC;
            true
        }
        // Empty is returned early above; an applier should not produce this
        // for a visible body, but if it does, treat it as no advance.
        ApplyOutcome::NoChange => {
            st.stats.record_apply_nochange();
            false
        }
    }
}

/// The paint destination `render_to` writes through. `write_budget` mirrors
/// [`util::write_all_retry`]'s contract: return the number of bytes actually
/// written, where a count below `bytes.len()` means the rest was DROPPED. The
/// abstraction exists so the render path — which models the tty as a
/// differential surface and must react to a dropped paint — can be exercised by
/// tests with a lossy in-memory sink instead of the real fd (#127).
trait TtySink {
    fn write_budget(&mut self, bytes: &[u8]) -> std::io::Result<usize>;
}

/// The production sink: the real terminal on `STDOUT`, with `write_all_retry`'s
/// 1000ms drain budget. Holds a raw fd (STDOUT is an `i32` const in this module).
struct FdSink(i32);

impl TtySink for FdSink {
    fn write_budget(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        util::write_all_retry(self.0, bytes, 1000)
    }
}

/// Write a critical one-shot terminal-control sequence (smcup on connect, rmcup
/// on exit) to STDOUT. These are not part of the differential frame stream, so a
/// dropped write can't be repainted — a lost smcup lands the first frame on the
/// primary screen, a lost rmcup strands the alt screen on exit. There is no
/// recovery for a one-shot teardown, but a short write must not vanish silently:
/// log it (a no-op unless POSH_DEBUG_LOG is armed) so it is diagnosable (#127).
fn write_display_control(what: &str, bytes: &[u8]) {
    match util::write_all_retry(STDOUT, bytes, 1000) {
        Ok(n) if n < bytes.len() => util::log_write(
            "render",
            &format!("dropped {} bytes of {what} (tty write budget spent)", bytes.len() - n),
        ),
        Ok(_) => {}
        Err(e) => util::log_write("render", &format!("{what} write failed: {e}")),
    }
}

/// mosh's output_new_frame: server state + prediction overlay + status
/// banner, diffed against what the tty currently shows. Thin wrapper over
/// [`render_to`] that paints to the real `STDOUT`.
fn render(st: &mut ClientState, now: u64) {
    render_to(st, now, &mut FdSink(STDOUT));
}

/// The render body, parameterized over the paint destination so it is testable
/// without the real fd. Composes the frame, writes it through `sink`, and — this
/// is the load-bearing part — reacts to a dropped write.
///
/// compose_frame already committed `last_drawn = next` (it models the tty as a
/// differential surface). If the sink can't drain the tty within its budget it
/// DROPS the un-written bytes — so on a short/failed write the physical screen
/// no longer matches last_drawn, and because we only ever emit diffs nothing
/// would ever repaint those cells again (the permanent top-line desync: a
/// dropped banner-clear leaves stale banner text under later output). Force a
/// full repaint next tick to resync, and don't advance last_painted_gen — this
/// generation did NOT (fully) reach the tty.
fn render_to<S: TtySink>(st: &mut ClientState, now: u64, sink: &mut S) {
    let bytes = if st.scroll_offset > 0 {
        compose_scroll_frame(st)
    } else {
        compose_frame(st, now)
    };
    // Time-to-paint (FDR 0006): a keystroke the predictor was fed this
    // iteration closes its sample here. It counts as a paint only when the
    // compose that followed it put a predicted cell (or cursor) on the tty;
    // an empty or prediction-free paint is the `unpainted` complement.
    let pending = st.paint_pending.take();
    let predicted_visible = !bytes.is_empty()
        && (st.last_render.painted_cells > 0 || st.last_render.cursor_painted);
    if bytes.is_empty() {
        st.stats.record_render_skip();
    } else {
        st.stats.record_render(bytes.len());
        let write_at = Instant::now();
        match sink.write_budget(&bytes) {
            Ok(n) if n == bytes.len() => {
                // #wedge (#83): the model generation now actually on the tty.
                st.last_painted_gen = st.server_term.generation();
                // Viewport recording (posh#197): tee exactly what reached the
                // tty — the composed viewport, predictions and walk-back
                // included. Only the full-write case; a dropped paint forces a
                // resync repaint next tick, which is recorded then.
                if let Some(rec) = st.record.as_mut() {
                    rec.output(&bytes);
                }
            }
            // A short write (n < len) dropped the rest, or a real I/O error hit
            // mid-paint: either way the tty diverged from last_drawn. Resync.
            _ => st.initialized = false,
        }
        if let Some(p) = pending.as_ref().filter(|_| predicted_visible) {
            st.stats.record_paint(PaintSample {
                total_us: p.key_at.elapsed().as_micros() as u64,
                predict_us: p.predict_us,
                compose_us: st.stats.last_compose_us(),
                write_us: write_at.elapsed().as_micros() as u64,
            });
        }
    }
    if pending.is_some() && !predicted_visible {
        st.stats.record_paint_unpainted();
    }
}

/// Builds this tick's escape stream (empty when the screen already
/// matches). Idle ticks skip the full-grid snapshot: with the model
/// unadvanced, the screen initialized, and no overlay live now or at the
/// previous compose, the diff is provably empty. Overlays are
/// time-driven, so "live" includes the lateness banner being DUE
/// (server_late), not just shown — predictions only change while active,
/// and a just-cleared overlay still gets one closing compose via
/// last_render_overlays. github #35.
fn compose_frame(st: &mut ClientState, now: u64) -> Vec<u8> {
    let model_state = (st.applied_num, st.server_term.generation());
    let palette_open = st.palette.as_ref().is_some_and(Palette::is_open);
    let establishing = st.establish.is_some();
    let overlays_live = st.predict.active()
        || !st.notify.message().is_empty()
        || st.notify.server_late(now)
        || palette_open
        || establishing
        || st.debug_banner;
    if st.initialized
        && model_state == st.last_render_state
        && !overlays_live
        && !st.last_render_overlays
    {
        // #wedge fast-path skip (#83): we're skipping because the model looks
        // unchanged since the last compose — but if that generation was never
        // actually painted (`last_painted_gen` lags), content sits in the model
        // unpainted and every idle tick re-skips it: the render-skip freeze.
        // Edge-triggered per generation so a long freeze logs once, not a storm.
        let gen = st.server_term.generation();
        if util::log_active() && gen != st.last_painted_gen && gen != st.last_skip_log_gen {
            st.last_skip_log_gen = gen;
            util::log_write(
                "render",
                &format!(
                    "fastpath skip while unpainted: frame={} gen={} painted={} alt={}",
                    st.applied_num,
                    gen,
                    st.last_painted_gen,
                    st.server_term.is_alt_screen() as u8,
                ),
            );
        }
        return Vec::new();
    }
    let prev_render_state = st.last_render_state;
    st.last_render_state = model_state;
    st.last_render_overlays = overlays_live;

    // Time the actual render compute (snapshot + prediction/banner overlay +
    // diff), excluding the idle fast-path above so the average reflects real
    // work. enabled() is read and dropped before the borrows below. A pending
    // time-to-paint sample needs this compose's cost whatever the log state.
    let compose_timer = (st.stats.instrument() || st.paint_pending.is_some()).then(Instant::now);
    // Optimistic echo gate (FDR 0006): when echo is unsafe (password prompt /
    // full-screen app) the optimistic model drops its pending overlay so the
    // authoritative paint stands; other models ignore this.
    st.predict.set_echo_safe(optimistic_echo_on(st));
    let base = Snapshot::from_term(&st.server_term);
    st.predict.cull(&base, now);
    // Metric bus (RFC 0007 §3): while a GP species is active, assemble the
    // client-local terminals from the authoritative screen + transport +
    // predictor feedback. Cheap field copies; skipped for the non-GP models so
    // they pay nothing. Server-forwarded/host terminals stay NaN until wired.
    if is_gp_species(st.predict_model) {
        let mut metrics = predict::gather_client_local(&base);
        metrics.fill_transport(
            st.wire.srtt(),
            st.wire.rto() as f64,
            st.wire.send_interval() as f64,
            st.outbox.pending().len() as f64,
        );
        // Render headroom from the most recent event-loop iteration + frame
        // compute costs (RFC 0007 §2). dump_vt_us is a server-side cost, so it
        // stays NaN client-side (folded into the server-forwarded work).
        let busy = st.stats.last_loop_busy_us();
        let idle = st.stats.last_loop_idle_us();
        let iter_us = busy + idle;
        let (fps, busy_frac) = if iter_us > 0 {
            (1_000_000.0 / iter_us as f64, busy as f64 / iter_us as f64)
        } else {
            (f64::NAN, f64::NAN)
        };
        metrics.fill_render_headroom(
            fps,
            busy_frac,
            st.stats.last_apply_us() as f64,
            st.stats.last_compose_us() as f64,
        );
        metrics.fill_predictor_feedback(&st.predict.stats());
        // Session-gate terminals: already client-side, no forwarding (the
        // alt-screen "indicator" of #97 — the client reconstructs it).
        metrics.fill_session_gate(st.server_term.is_alt_screen(), st.echo_on);
        // Remote terminals decoded from the server's CAP_METRICS (RFC 0007 §3).
        metrics.fill_remote(st.remote_metrics);
        st.last_metrics = metrics;
        // Feed the assembled vector to the predictor (the evolved controller
        // consumes it; other models ignore it) before the next keystroke, so the
        // champion's policy reads the current metrics.
        st.predict.set_metrics(&st.last_metrics);
    }
    let mut next = base;
    // Default title: a session that has set no title of its own shows
    // `host:session` on the outer terminal, so an attach — and a switch from
    // a titled session — never leaves a stale or foreign title in place.
    if next.title.is_empty() {
        let process = st.session_activity.as_ref().map(|a| a.process.as_str());
        if let Some(t) = crate::picker::default_title_with(process) {
            next.title = t;
        }
    }
    // The safety gate above both axes (RFC 0007 §5.1): while the remote PTY has
    // ECHO off (a password prompt) or the alternate screen is up, predictions
    // do not reach the screen — not just optimistic's (which also drops its
    // overlay via set_echo_safe). Before the predictor/renderer split the mosh
    // models' tentative hold and adaptive trigger happened to mask most of
    // this; now the renderer paints immediately, so the gate must be explicit.
    // The `always` model is the deliberate exception: it bypasses the gate
    // entirely (predict immediately everywhere, correct on the next server
    // frame — see `render_gate_open`).
    st.last_render = if render_gate_open(st) {
        st.predict.render(&mut next, &*st.renderer)
    } else {
        predict::RenderOutcome::default()
    };
    // The establish modal (posh#195) and the command palette both sit above the
    // session (greyed) but below the banner, and reuse the same compositing.
    // They are mutually exclusive: the palette can't open before the session is
    // up, and the establish modal is torn down on the first frame. The establish
    // modal takes precedence while it is up.
    if establishing {
        if let Some(m) = st.establish.as_ref() {
            composite_palette(&mut next, m.screen(), st.rows, st.cols);
        }
    } else if palette_open {
        if let Some(rterm) = st.palette.as_ref().and_then(Palette::screen) {
            composite_palette(&mut next, rterm, st.rows, st.cols);
        }
    }
    st.notify.adjust(now);
    st.notify.apply(&mut next, now);
    if st.debug_banner {
        apply_debug_banner(st, &mut next, now);
    }

    let wheel = wheel_active(st);
    let bytes = display::new_frame_opt(
        st.initialized,
        &st.last_drawn,
        &next,
        wheel,
        st.last_wheel,
        st.scroll_opt,
    );
    st.initialized = true;
    st.last_wheel = wheel;
    // #wedge (#83): on an empty paint where the generation advanced (the
    // render-skip suspect), check whether the composited grid ACTUALLY differed
    // from what we last drew — `grids_differ=1` is the smoking gun (content-blind
    // new_frame_opt), `=0` is a benign no-op gen bump (cursor move, etc.).
    // Computed BEFORE last_drawn is overwritten, and only in this rare case so
    // the full-grid compare stays off the hot path even with default-on logging.
    let gen_advanced = model_state.1 != prev_render_state.1;
    let grids_differ = util::log_active() && bytes.is_empty() && gen_advanced && next != st.last_drawn;
    st.last_drawn = next;
    if util::log_active() && bytes.is_empty() && gen_advanced {
        util::log_write(
            "render",
            &format!(
                "empty paint: frame={} gen {}->{} grids_differ={} alt={}",
                st.applied_num,
                prev_render_state.1,
                model_state.1,
                grids_differ as u8,
                st.server_term.is_alt_screen() as u8,
            ),
        );
    }
    if let Some(t) = compose_timer {
        st.stats.record_compose_us(t.elapsed().as_micros() as u64);
    }
    bytes
}

/// Builds the scroll-view escape stream (FDR 0005) via the shared
/// [`scrollview::compose_scroll_frame`], threading this client's fields: the
/// scroll offset + memo, the accumulated ring and the count of history rows
/// still arriving ([`history_arriving`]), the server model, the tty size,
/// and the render bookkeeping (`initialized`/`last_drawn`) it advances like any
/// live frame. `scroll_opt` carries the palette scroll-shortcut toggle.
fn compose_scroll_frame(st: &mut ClientState) -> Vec<u8> {
    scrollview::compose_scroll_frame(
        st.scroll_offset,
        &st.scrollback,
        history_arriving(st),
        &st.server_term,
        st.rows,
        st.cols,
        &mut st.last_scroll_state,
        &mut st.initialized,
        &mut st.last_drawn,
        st.scroll_opt,
    )
}

/// Snapshots the prediction engine's display gauges for the stats log.
fn predict_sample(stats: &predict::PredictorStats) -> PredictSample {
    let (correct, nocredit, incorrect) = stats.outcomes;
    let (nocredit_unknown, nocredit_blank, nocredit_matched) = stats.nocredit_reasons;
    PredictSample {
        active: stats.active,
        shown: stats.shown_cells,
        epoch_lag: stats.epoch_lag,
        resets: stats.mispredict_resets,
        correct,
        nocredit,
        incorrect,
        nocredit_unknown,
        nocredit_blank,
        nocredit_matched,
    }
}

/// The capability table this client advertises in every message (the
/// protocol is connectionless): protocol version, "I understand exit-status
/// frames", and — unless this is the post-resize message that must cease
/// scrollback (RFC 0002 §4) — "I keep a scrollback ring and understand
/// BODY_SCROLLBACK" with payload 0 requesting the server's default ring
/// depth (RFC 0002 §1). Consumes the one-shot resize suppression.
fn outgoing_caps(st: &mut ClientState) -> Vec<caps::Cap> {
    let mut extra = vec![
        caps::Cap {
            id: caps::CAP_EXIT_STATUS,
            payload: vec![],
        },
        // Base-integrity (RFC 0006): always advertised. It's a pure safety check
        // -- verify the diff base before applying -- at a negligible cost (4
        // bytes per Diff), so there is no opt-in gate like CAP_MORPH.
        caps::Cap {
            id: caps::CAP_BASE_SUM,
            payload: vec![],
        },
    ];
    if st.suppress_scrollback_once {
        st.suppress_scrollback_once = false;
    } else {
        // Scrollback stream v2 (RFC 0009 §1): always advertise SCROLLBACK2 —
        // it doubles as the per-message ack (epoch + cumulative rows). Keep
        // the v1 SCROLLBACK entry only until the server acknowledges v2, so a
        // v1-only server still provides RFC 0002 scrollback.
        extra.push(caps::encode_scrollback2_client(&caps::Scrollback2Client {
            ring_depth: 0,
            epoch: st.sb2_epoch.unwrap_or(0),
            acked_rows: st.sb2_rows,
        }));
        if st.sb2_epoch.is_none() {
            extra.push(caps::Cap {
                id: caps::CAP_SCROLLBACK,
                payload: vec![0],
            });
        }
    }
    // Incremental frame sync (#15): advertise CAP_MORPH only behind the
    // POSH_FRAMESYNC=morph opt-in. A default session never sends it, so the
    // server selects DumpDiff and the byte stream is unchanged.
    if st.framesync.advertises_morph() {
        extra.push(caps::Cap {
            id: caps::CAP_MORPH,
            payload: vec![],
        });
    }
    // posh#225 Stage 2 (RFC 0008 §3.2): ask for send-time delivery. Every
    // message, like SCROLLBACK2: the M2 bridge forms the daemon Init from
    // the first message it sees on a channel.
    if st.paced {
        extra.push(caps::encode_paced());
    }
    // posh#225 Stage 4 (RFC 0009 §3.1): ask for the v2 extent, so a forward
    // jump can be told apart from a lost body. Init-persistent and every
    // message for the same reason as CAP_PACED — including the
    // resize-suppressed one, which may be the first a fresh M2 channel sees.
    extra.push(caps::encode_scrollback2_extent_request());
    // Server transport-state piggyback (#6) + agent-endpoint diag (FDR 0004):
    // ask the server to attach its live state in a debug posture OR
    // when agent forwarding is active (so the agent-forwarding palette can show
    // both ends). A default session — neither — leaves this unsent.
    if st.want_server_diag || st.agent.is_some() {
        extra.push(caps::Cap {
            id: caps::CAP_DIAG,
            payload: vec![],
        });
    }
    // RFC 0013: a resync drops the held identity FIRST (the server behind
    // this address may have been replaced), then the request rides every
    // message until an identity is held — reliable delivery, zero cost at
    // steady state. The on-demand state request rides only while the
    // palette-armed window is open.
    let resync = st.flags & sync::CLIENT_FLAG_RESYNC != 0;
    if resync {
        st.server_ident = None;
    }
    // RFC 0014: our own identity + echo/transport state, unsolicited.
    extra.extend(client_introspection_caps(st, now_ms(), resync));
    if st.server_ident.is_none() {
        extra.push(caps::Cap {
            id: caps::CAP_SERVER_IDENT,
            payload: vec![],
        });
    }
    if now_ms() < st.state_request_until {
        extra.push(caps::Cap {
            id: caps::CAP_SERVER_STATE,
            payload: vec![],
        });
    }
    // RFC 0013 §5.2: the activity-label request rides every message (two
    // bytes); the far end answers on the first request and on change only,
    // so steady state costs nothing beyond the request itself.
    extra.push(caps::Cap {
        id: caps::CAP_SESSION_ACTIVITY,
        payload: vec![],
    });
    // RFC 0016 §2/§3: the push-cmd offer request beside it, and a pending
    // request until its re-home lands. Only the M2 bridge forwards them.
    extra.push(caps::encode_push_cmd());
    extra.extend(push_request_cap(st, now_ms()));
    // Evolved predictor (RFC 0007 §3): request the server's remote-host metric
    // terminals only when a GP species is active, so a default session never
    // negotiates CAP_METRICS and pays no per-frame overhead.
    if is_gp_species(st.predict_model) {
        extra.push(caps::Cap {
            id: caps::CAP_METRICS,
            payload: vec![],
        });
    }
    // Agent forwarding (FDR 0004): advertise AGENT_FORWARD whenever the proxy
    // is active so the server may begin opening channels; emit AGENT_DATA
    // chunks + AGENT_ACK only once the server has advertised back (RFC 0001:
    // not before seeing the peer's AGENT_FORWARD). BASELINE ONLY: on
    // enveloped connections ids 6/7/8 are retired (RFC 0011 §7) — agent
    // traffic rides its own channels, and the server needs no capability to
    // know forwarding is on (the -A bootstrap flag already told it).
    if st.agent.is_some() && !st.enveloped {
        extra.push(caps::Cap {
            id: caps::CAP_AGENT_FORWARD,
            payload: vec![],
        });
        if st.agent_seen {
            let data = caps::encode_agent_data(
                st.agent_stream.send_base(),
                st.agent_stream.pending(),
            );
            // Count what was ACTUALLY encoded, not what was pending (#142).
            st.agent_stream.mark_sent(
                data.iter()
                    .map(|c| c.payload.len() - caps::AGENT_DATA_OFFSET_LEN)
                    .sum::<usize>(),
            );
            extra.extend(data);
            extra.push(caps::encode_agent_ack(st.agent_stream.recv_ack()));
        }
    }
    caps::own_table(&extra)
}
/// Encodes this iteration's `ClientMessage`, consuming the one-shot flags
/// and stamping `last_send` — the session half of the RFC 0011 §4.1-ordered
/// send in `drive_client` (which seals and fragments the returned bytes).
fn encode_message(st: &mut ClientState) -> Vec<u8> {
    let msg = ClientMessage {
        flags: st.flags,
        caps: outgoing_caps(st),
        acked_frame: st.applied_num,
        rows: st.rows,
        cols: st.cols,
        input_base: st.outbox.base(),
        input: st.outbox.pending().to_vec(),
    };
    // CLIENT_FLAG_ESCAPE, the server-logging toggles, and the resync request are
    // one-shot: they rode this message, so clear them now (the server acts
    // idempotently on repeats, and the user can retry if this datagram is lost).
    // SHUTDOWN stays sticky.
    st.flags &= !(sync::CLIENT_FLAG_ESCAPE
        | sync::CLIENT_FLAG_LOG_ON
        | sync::CLIENT_FLAG_LOG_OFF
        | sync::CLIENT_FLAG_RESYNC);
    st.last_send = now_ms();
    msg.encode()
}

fn send_message(st: &mut ClientState) {
    // RFC 0011 §1/§2 (enveloped mode only): the session-channel envelope is
    // prepended ABOVE fragmentation, once per instruction. Baseline mode
    // sends the encoded message byte-identically. The mux path relays the
    // whole encoded message over IPC — sealing and fragmentation are the
    // daemon's job on its wire channel.
    let encoded = encode_message(st);
    match &mut st.wire {
        Wire::Udp(c) => {
            let wire = channel::seal_instruction(st.enveloped, &encoded);
            for frag in st
                .fragmenter
                .make_fragments(&wire, sync::FRAGMENT_CONTENTS_MAX)
            {
                let _ = c.send(&frag.to_bytes());
            }
        }
        Wire::Mux(t) => t.send_msg(&encoded),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_families_on_loopback() {
        // Numeric literals resolve to themselves; family filters apply.
        let v4 = resolve("127.0.0.1", 1234, Family::Auto).unwrap();
        assert!(v4.is_ipv4());
        let v4 = resolve("127.0.0.1", 1234, Family::Inet).unwrap();
        assert!(v4.is_ipv4());
        let v6 = resolve("::1", 1234, Family::Inet6).unwrap();
        assert!(v6.is_ipv6());
        assert_eq!(v6.port(), 1234);
        // Family mismatch is an error rather than a silent fallback.
        assert!(resolve("127.0.0.1", 1234, Family::Inet6).is_err());
        assert!(resolve("::1", 1234, Family::Inet).is_err());
    }

    #[test]
    fn grab_mouse_parse() {
        use GrabMouse::*;
        assert_eq!(GrabMouse::parse(None).unwrap(), Off);
        assert_eq!(GrabMouse::parse(Some("")).unwrap(), Off);
        assert_eq!(GrabMouse::parse(Some("off")).unwrap(), Off);
        assert_eq!(GrabMouse::parse(Some("never")).unwrap(), Off);
        assert_eq!(GrabMouse::parse(Some("on")).unwrap(), On);
        assert_eq!(GrabMouse::parse(Some("always")).unwrap(), On);
        assert_eq!(GrabMouse::parse(Some("1")).unwrap(), On);
        assert!(GrabMouse::parse(Some("sometimes")).is_err());
    }

    // The `MouseFilter` unit tests (wheel→arrows, lossless round-trip, split
    // reassembly, grab-flip hand-back, bounded partial, scroll-mode ticks) moved
    // with the filter into `remote::scrollview`.

    #[test]
    fn wheel_active_requires_primary_screen_without_app_mouse_mode() {
        let mut st = test_state(5, 20);
        // Bare prompt, primary screen, no app mouse mode → wheel intercepted.
        assert!(wheel_active(&st));
        // App enables mouse tracking → posh steps back, passes events through.
        st.server_term.process(b"\x1b[?1000h");
        assert!(!wheel_active(&st));
        // No app mouse mode again, but on the alt screen → no scrollback there.
        st.server_term.process(b"\x1b[?1000l\x1b[?1049h");
        assert!(!wheel_active(&st));
    }

    #[test]
    fn echo_safe_gate_requires_echo_on_and_primary_screen() {
        // FDR 0006: echo-safety is computed from the remote PTY echoing AND the
        // primary screen being active. Echo-off (password) or alt-screen
        // (full-screen app) suppress. The model decides what to do with the
        // flag via set_echo_safe — the optimistic model drops its overlay, mosh
        // ignores it — so this gate is now model-independent.
        let mut st = test_state(24, 80);
        st.predict = predict::build(PredictionModel::Optimistic, RenderStyle::Replace, false).0;

        assert!(!optimistic_echo_on(&st), "default echo_on=false => off");

        st.echo_on = true;
        assert!(optimistic_echo_on(&st), "echo on, primary screen => on");

        st.server_term.process(b"\x1b[?1049h"); // enter alt screen
        assert!(st.server_term.is_alt_screen());
        assert!(!optimistic_echo_on(&st), "alt-screen suppresses");
        st.server_term.process(b"\x1b[?1049l");

        st.echo_on = false;
        assert!(!optimistic_echo_on(&st), "echo off (password) suppresses");
    }

    #[test]
    fn always_model_predicts_unconditionally_including_at_a_password_prompt() {
        // The `always` model bypasses the RFC 0007 §5.1 safety gate entirely:
        // paint every keystroke immediately in every context — full-screen
        // TUI, password prompt, ordinary shell — and let the next server frame
        // correct it. The transient password glyph is accepted by the `always`
        // selection by name (UX responsiveness over the gate).
        let mut st = test_state(24, 80);
        st.predict_model = PredictionModel::Always;

        // Full-screen app (alt-screen up, echo off): the universal gate would
        // suppress; `always` renders.
        st.echo_on = false;
        st.server_term.process(b"\x1b[?1049h");
        assert!(st.server_term.is_alt_screen());
        assert!(!optimistic_echo_on(&st), "the universal gate suppresses a TUI");
        assert!(render_gate_open(&st), "`always` ignores the alt-screen signal");

        // Primary-screen password prompt (echo off, no alt-screen): `always`
        // predicts here too, by request.
        st.server_term.process(b"\x1b[?1049l");
        assert!(!st.server_term.is_alt_screen());
        assert!(
            render_gate_open(&st),
            "`always` predicts even at a primary-screen password prompt"
        );

        // A normal cooked-mode shell prompt: echo on, primary screen — render.
        st.echo_on = true;
        assert!(render_gate_open(&st), "`always` predicts at an ordinary prompt");

        // The exception is scoped to `always`: adaptive keeps the universal
        // gate and stays suppressed at a password prompt.
        st.predict_model = PredictionModel::Adaptive;
        st.echo_on = false;
        assert!(!st.server_term.is_alt_screen());
        assert!(!render_gate_open(&st), "adaptive keeps the universal gate");
    }

    #[test]
    fn resolve_ipv6_literal_with_brackets_in_port_form() {
        let addr = resolve("::1", 60001, Family::Auto).unwrap();
        match addr {
            SocketAddr::V6(a) => assert_eq!(a.ip().to_string(), "::1"),
            SocketAddr::V4(_) => panic!("expected v6"),
        }
    }

    /// A real RawMode over a throwaway pty slave. `dispatch_palette_action`
    /// needs a `&RawMode` (the suspend command restores/re-enters raw mode).
    fn pty_raw_mode() -> RawMode {
        // SAFETY: openpty fills m/s with valid fds; the slave is a tty, which is
        // all RawMode::enable needs. The fds intentionally leak for the test.
        unsafe {
            let (mut m, mut s) = (0, 0);
            assert_eq!(
                libc::openpty(
                    &mut m,
                    &mut s,
                    std::ptr::null_mut(),
                    std::ptr::null::<libc::termios>() as *mut _,
                    std::ptr::null_mut(),
                ),
                0,
                "openpty"
            );
            let _ = m; // keep the pty pair alive for the test
            RawMode::enable(s).unwrap()
        }
    }

    #[test]
    fn dispatch_shell_open_sets_escape_flag() {
        // The palette's "Shell out" command sets CLIENT_FLAG_ESCAPE (FDR 0008)
        // and asks to send promptly.
        let raw = pty_raw_mode();
        let mut st = test_state(24, 80);
        let send = dispatch_palette_action(&mut st, &raw, "shell.open", &json!({}), 0);
        assert!(send, "shell-out asks to send promptly");
        assert_ne!(st.flags & sync::CLIENT_FLAG_ESCAPE, 0, "escape flag set");
    }

    /// RFC 0016 §5: exactly one of *Push shell* / *Shell out* — push when the
    /// daemon offered it on this attach, the FDR 0008 overlay otherwise.
    #[test]
    fn the_palette_offers_push_shell_when_the_daemon_does_and_shell_out_otherwise() {
        let methods = |push_offered: bool| -> Vec<(String, String)> {
            palette_commands(false, true, false, false, push_offered, &no_stack())
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|c| {
                    let m = c["action"]["method"].as_str()?;
                    m.starts_with("shell.").then(|| (c["name"].as_str().unwrap().to_string(), m.to_string()))
                })
                .collect()
        };
        assert_eq!(methods(true), [("Push shell".to_string(), "shell.push".to_string())]);
        assert_eq!(methods(false), [("Shell out (server)".to_string(), "shell.open".to_string())]);
    }

    /// RFC 0016 §2: the offer request rides every message, beside the
    /// activity-label request; a frame carrying the offer marks this attach.
    #[test]
    fn push_cmd_is_requested_on_every_message_and_the_offer_is_held() {
        let mut st = test_state(5, 40);
        assert!(caps::find(&outgoing_caps(&mut st), caps::CAP_PUSH_CMD).is_some());
        assert!(!st.push_offered);
        let frame = ServerFrame {
            flags: 0,
            caps: vec![caps::encode_push_cmd()],
            frame_num: 1,
            input_ack: 0,
            echo_ack: 0,
            body: FrameBody::Full(Terminal::with_scrollback(5, 40, 0).dump_vt()),
        };
        assert!(process_frame(&mut st, &frame));
        assert!(st.push_offered);
    }

    /// RFC 0016 §3/§5: `shell.push` sets a pending nonzero token that rides
    /// every message until the re-home lands (which clears it and the
    /// notice), or until 10 s pass (which drops it and says so).
    #[test]
    fn a_push_request_rides_every_message_until_the_rehome_lands_or_times_out() {
        let raw = pty_raw_mode();
        let mut st = test_state(5, 40);
        assert!(dispatch_palette_action(&mut st, &raw, "shell.push", &json!({}), 1_000), "send promptly");
        assert_eq!(st.notify.message(), OPENING_SHELL);
        let token = |st: &mut ClientState, now| {
            push_request_cap(st, now).map(|c| caps::decode_push_cmd_request(&c.payload).expect("a valid token"))
        };
        let first = token(&mut st, 1_000).expect("the request rides");
        assert_eq!(token(&mut st, 5_000), Some(first), "the same token each message");

        note_rehome(&mut st, 5_500);
        assert_eq!(token(&mut st, 5_600), None, "the re-home ends it");
        assert_eq!(st.notify.message(), "", "and clears the notice");

        dispatch_palette_action(&mut st, &raw, "shell.push", &json!({}), 20_000);
        assert!(token(&mut st, 29_999).is_some());
        assert_eq!(token(&mut st, 30_001), None, "10 s without a re-home");
        assert_eq!(st.notify.message(), "push shell: no answer from the session");
    }

    /// posh#284 finding 3b: before any frame, the first message is resent
    /// on the RTO, not the 3 s heartbeat.
    #[test]
    fn the_first_message_is_resent_on_the_rto_until_a_frame_is_heard() {
        assert_eq!(session_send_due_at(10_000, 1_000, false, true, false), 11_000);
    }

    #[test]
    fn an_established_client_keeps_the_heartbeat_cadence() {
        assert_eq!(
            session_send_due_at(10_000, 1_000, false, false, false),
            10_000 + HEARTBEAT_INTERVAL
        );
        assert_eq!(session_send_due_at(10_000, 700, true, false, true), 10_700, "pending input");
    }

    #[test]
    fn the_mux_pre_establish_resend_has_a_floor() {
        assert_eq!(
            session_send_due_at(10_000, 50, false, true, true),
            10_000 + MUX_PRE_ESTABLISH_RESEND_FLOOR_MS
        );
        assert_eq!(session_send_due_at(10_000, 50, false, true, false), 10_050, "UDP: no floor");
    }

    #[test]
    fn a_connected_endpoint_has_no_client_side_first_frame_deadline() {
        use crate::remote::mux::MuxConnState;
        assert_eq!(first_frame_deadline_ms(15_000, Some(MuxConnState::Connected), None), 0);
    }

    #[test]
    fn a_reconnecting_endpoint_keeps_the_fixed_deadline() {
        use crate::remote::mux::MuxConnState;
        for s in [MuxConnState::Reconnecting, MuxConnState::Bootstrapping, MuxConnState::Draining] {
            assert_eq!(first_frame_deadline_ms(15_000, Some(s), None), 15_000, "{s:?}");
        }
        assert_eq!(first_frame_deadline_ms(15_000, None, None), 15_000, "UDP is unchanged");
        assert_eq!(first_frame_deadline_ms(15_000, None, Some("5")), 15_000, "UDP ignores it");
    }

    #[test]
    fn mux_fallback_tmout_env_restores_the_fixed_deadline() {
        use crate::remote::mux::MuxConnState;
        assert_eq!(first_frame_deadline_ms(15_000, Some(MuxConnState::Connected), Some("15")), 15_000);
        assert_eq!(first_frame_deadline_ms(15_000, Some(MuxConnState::Reconnecting), Some("40")), 40_000);
        assert_eq!(
            first_frame_deadline_ms(15_000, Some(MuxConnState::Connected), Some("soon")),
            0,
            "unparsable: the default rule"
        );
    }

    #[test]
    fn fast_establish_gate_is_default_on_with_off_switch() {
        assert!(fast_establish_from(None));
        assert!(fast_establish_from(Some("1")));
        assert!(!fast_establish_from(Some("0")));
        assert!(!fast_establish_from(Some("off")));
    }

    /// posh#283: a hung-up terminal reads EOF on every poll. Only the first
    /// EOF may ask to send at once; resending the shutdown on every pass
    /// sent one datagram per loop turn until the server's ack came back.
    #[test]
    fn stdin_eof_sends_once() {
        let mut st = test_state(24, 80);
        assert!(stdin_eof(&mut st), "the first EOF sends the shutdown at once");
        assert!(st.shutdown_requested);
        let at = st.shutdown_requested_at;
        assert!(!stdin_eof(&mut st), "a repeated EOF does not send again");
        assert_eq!(st.shutdown_requested_at, at, "nor restart the grace");
    }

    #[test]
    fn dispatch_quit_requests_shutdown() {
        let raw = pty_raw_mode();
        let mut st = test_state(24, 80);
        let send = dispatch_palette_action(&mut st, &raw, "app.quit", &json!({}), 0);
        assert!(send, "quit asks to send promptly");
        assert!(st.shutdown_requested, "quit requests shutdown");
    }

    /// posh#197: the palette entry is a state-reflecting toggle — "Start
    /// recording" when off, "Stop recording" while a recording is live.
    #[test]
    fn palette_commands_recording_toggle_reflects_state() {
        let names = |recording: bool| -> Vec<String> {
            palette_commands(false, true, false, recording, false, &no_stack())
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|c| c["name"].as_str().map(String::from))
                .collect()
        };
        assert!(
            names(false).iter().any(|n| n == "Start recording"),
            "{:?}",
            names(false)
        );
        assert!(
            names(true).iter().any(|n| n == "Stop recording"),
            "{:?}",
            names(true)
        );
    }

    /// posh#197: `record.set` is a client-local toggle that starts a `.castx`
    /// (writing a real file under the socket-dir scheme) and stops it, dropping
    /// the recorder so its `Drop` finalizes the file.
    #[test]
    fn dispatch_record_set_toggles_recording() {
        let raw = pty_raw_mode();
        let mut st = test_state(6, 40);
        assert!(
            !dispatch_palette_action(&mut st, &raw, "record.set", &json!({ "enabled": true }), 0),
            "record.set is client-local — no wire send"
        );
        assert!(st.record.is_some(), "recording started");
        let path = st.record.as_ref().unwrap().path.clone();
        dispatch_palette_action(&mut st, &raw, "record.set", &json!({ "enabled": false }), 0);
        assert!(st.record.is_none(), "recording stopped");
        assert!(path.exists(), "the .castx was written to {}", path.display());
        let _ = std::fs::remove_file(&path);
    }

    /// posh#256: the recording is written on the CLIENT's host (the sink dir is
    /// resolved from this process's environment), which need not be the host
    /// the session runs on — so the start/stop notice names that host. The
    /// dialog title carries it; the body stays the bare path so *Copy* yields
    /// exactly the path.
    #[test]
    fn recording_notices_name_the_client_host() {
        assert_eq!(recording_title("started", "flic"), "recording started on flic");
        assert_eq!(recording_title("saved", "flic"), "recording saved on flic");

        // Without a renderer the notice degrades to the banner, which must
        // still say which host holds the file.
        let raw = pty_raw_mode();
        let mut st = test_state(6, 40);
        let host = diag::client_hostname();
        assert!(!host.is_empty());
        dispatch_palette_action(&mut st, &raw, "record.set", &json!({ "enabled": true }), 0);
        let path = st.record.as_ref().expect("recording started").path.clone();
        assert_eq!(
            st.notify.message(),
            format!("recording started on {host}: {}", path.display())
        );
        dispatch_palette_action(&mut st, &raw, "record.set", &json!({ "enabled": false }), 0);
        assert_eq!(
            st.notify.message(),
            format!("recording saved on {host}: {}", path.display())
        );
        let _ = std::fs::remove_file(&path);
    }

    /// posh#197 end-to-end at the tee layer: with a recorder live, a rendered
    /// server frame lands as `o` events and a keystroke as an `i` event in the
    /// `.castx`, and the header carries the poshterity block. This is the
    /// instrument #197 will be captured with — replayable by `poshterity`.
    #[test]
    fn recording_tees_output_and_input_into_a_castx() {
        use poshterity::castx::{EventCode, Reader};
        let (rows, cols) = (6u16, 40u16);
        let mut st = test_state(rows, cols);
        st.echo_on = true;
        let (p, r) = predict::build(PredictionModel::Always, RenderStyle::Replace, false);
        st.predict = p;
        st.renderer = r;
        st.predict_model = PredictionModel::Always;

        let path =
            std::env::temp_dir().join(format!("posh-rectest-{}.castx", std::process::id()));
        let _ = std::fs::remove_file(&path);
        st.record = ViewportRecorder::start(path.clone(), rows, cols);
        assert!(st.record.is_some(), "recorder opened");

        let mut term = Terminal::with_scrollback(rows, cols, 0);
        term.process(b"$ ");
        let frame = ServerFrame {
            flags: 0,
            caps: vec![],
            frame_num: 1,
            input_ack: 0,
            echo_ack: 0,
            body: FrameBody::Full(term.dump_vt()),
        };
        assert!(apply_frame(&mut st, &frame));
        render_to(&mut st, 0, &mut SwallowSink); // output teed
        assert!(process_user_input(&mut st, b"x", Instant::now())); // input teed
        render_to(&mut st, 1, &mut SwallowSink);

        st.record = None; // Drop finalizes the .castx
        let doc = std::fs::read_to_string(&path).expect("recording written");
        let _ = std::fs::remove_file(&path);

        let mut rd = Reader::new(&doc);
        let hdr = rd.header().expect("header");
        assert_eq!((hdr.width, hdr.height), (cols, rows));
        assert!(hdr.poshterity.is_some(), "poshterity header block present");
        let (mut saw_output, mut saw_input) = (false, false);
        while let Some(ev) = rd.next_event() {
            match ev.unwrap().code {
                EventCode::Output => saw_output = true,
                EventCode::Input => saw_input = true,
                _ => {}
            }
        }
        assert!(saw_output, "the viewport output was teed as `o` events");
        assert!(saw_input, "the keystroke was teed as an `i` event");
    }

    /// posh#194 / FDR 0016 regression: a remote shell exiting over an M2 mux
    /// session channel sends FLAG_SHUTDOWN (→ shutdown_seen, with the exit
    /// status + cause on `st`) and then closes the channel in the SAME poll
    /// drain, so the close is the last place that can record the end. It MUST
    /// record `Ended` — before the fix the shell-exit close was mis-scored
    /// `Quit` and then dropped entirely, so `run()`'s auto-pop had no end to
    /// act on and the whole viewport exited instead of returning to the
    /// session beneath.
    #[test]
    fn mux_channel_close_records_the_shell_exit_so_auto_pop_can_fire() {
        use crate::picker::AttachEnd;
        use posh_proto::caps::SessionEnd;

        // Shell exited: FLAG_SHUTDOWN seen (status 3, cause Exited), we did NOT
        // ask to leave. The close must be recorded as Ended — the red case.
        assert_eq!(
            mux_channel_close_end(false, true, 3, Some(SessionEnd::Exited), b""),
            Some(AttachEnd::Ended {
                code: 3,
                cause: Some(SessionEnd::Exited),
            }),
            "a shell-exit close over mux must record Ended so the stack pops",
        );
        // We asked to leave (quit / detach / switch): a Quit, which never pops.
        assert_eq!(
            mux_channel_close_end(true, true, 0, None, b""),
            Some(AttachEnd::Quit),
        );
        // Pre-posh#194 bridge: no shutdown frame, the exit status rides the
        // close payload.
        assert_eq!(
            mux_channel_close_end(false, false, 0, None, &crate::session::ipc::encode_exit(7)),
            Some(AttachEnd::Ended { code: 7, cause: None }),
        );
        // Neither: the daemon/endpoint dropped us — a Lost carrying the reason.
        // (The payload must not be a bare 4-byte exit code, which `decode_exit`
        // would read as a pre-posh#194 Ended.)
        assert!(matches!(
            mux_channel_close_end(false, false, 0, None, b"endpoint gone"),
            Some(AttachEnd::Lost(_)),
        ));
    }

    /// FDR 0016: a picker selection records its target for the front door's
    /// re-attach loop and ends this attach like Quit (a switch is a re-dial).
    #[test]
    fn dispatch_session_switch_records_target_and_requests_shutdown() {
        let _g = crate::picker::switch_test_guard();
        let raw = pty_raw_mode();
        let mut st = test_state(24, 80);
        // The selection IS the whole answer: a transition never kills, so
        // nothing is asked in between.
        let send = dispatch_palette_action(
            &mut st,
            &raw,
            "session.switch",
            &json!({ "target": "box:dev" }),
            0,
        );
        assert!(send, "a switch asks to send the shutdown promptly");
        assert!(st.shutdown_requested, "a switch ends this attach");
        assert_eq!(
            crate::picker::dispatch(crate::picker::Event::AttachReturned),
            [crate::picker::Effect::Dial { target: "box:dev".into() }]
        );
        // No target: nothing recorded, nothing ended. (From a clean state:
        // the transition above is still pending until an attach ENTERS it.)
        crate::picker::reset_for_test();
        let mut st = test_state(24, 80);
        assert!(!dispatch_palette_action(&mut st, &raw, "session.switch", &json!({}), 0));
        assert!(!st.shutdown_requested);
        assert_eq!(
            crate::picker::dispatch(crate::picker::Event::AttachReturned),
            [crate::picker::Effect::Exit { end: None, skipped: Vec::new() }],
            "nothing was recorded, so there is nowhere to go"
        );
        crate::picker::reset_for_test();
    }

    #[test]
    fn dispatch_resync_sets_one_shot_resync_flag() {
        // The palette's "Reset & resync" command sets CLIENT_FLAG_RESYNC and asks
        // to send promptly so the server forces a Full keyframe (#wedge).
        let raw = pty_raw_mode();
        let mut st = test_state(24, 80);
        let send = dispatch_palette_action(&mut st, &raw, "session.resync", &json!({}), 0);
        assert!(send, "resync asks to send promptly");
        assert_ne!(st.flags & sync::CLIENT_FLAG_RESYNC, 0, "resync flag set");
    }

    #[test]
    fn resync_banner_clears_once_full_applies() {
        // #93: "Reset & resync" sets a sticky "resyncing…" banner; the forced
        // Full keyframe applying must drop it, otherwise it persists forever.
        let raw = pty_raw_mode();
        let mut st = test_state(3, 20);
        let _ = dispatch_palette_action(&mut st, &raw, "session.resync", &json!({}), 0);
        assert_eq!(
            st.notify.message(),
            "resyncing\u{2026}",
            "resync sets the sticky banner"
        );
        let full = ServerFrame {
            flags: 0,
            caps: vec![],
            frame_num: 1,
            input_ack: 0,
            echo_ack: 0,
            body: FrameBody::Full(b"recovered".to_vec()),
        };
        assert!(apply_frame(&mut st, &full));
        assert_eq!(
            st.notify.message(),
            "",
            "the applied Full clears the resync banner"
        );
    }

    #[test]
    fn resync_banner_survives_an_unrelated_diff() {
        // A Diff advancing the model is not the resync result, so the banner
        // must stay up until the forced Full lands (#93).
        let raw = pty_raw_mode();
        let mut st = test_state(3, 20);
        let base = ServerFrame {
            flags: 0,
            caps: vec![],
            frame_num: 1,
            input_ack: 0,
            echo_ack: 0,
            body: FrameBody::Full(b"a".to_vec()),
        };
        assert!(apply_frame(&mut st, &base));
        let _ = dispatch_palette_action(&mut st, &raw, "session.resync", &json!({}), 0);
        let diff = ServerFrame {
            frame_num: 2,
            body: FrameBody::Diff {
                base: 1,
                base_sum: None,
                diff: sync::make_diff(b"a", b"ab"),
            },
            ..base
        };
        assert!(apply_frame(&mut st, &diff));
        assert_eq!(
            st.notify.message(),
            "resyncing\u{2026}",
            "a Diff must not clear the resync banner"
        );
    }

    #[test]
    fn dispatch_forensics_without_wedge_reports_nothing_pending() {
        // The "Dump wedge forensics" command is local (no wire send) and, with
        // no apply-stall pending, says so rather than writing a stale bundle.
        let raw = pty_raw_mode();
        let mut st = test_state(24, 80);
        let send = dispatch_palette_action(&mut st, &raw, "session.forensics", &json!({}), 0);
        assert!(!send, "forensics capture is local, no wire send");
        assert!(
            st.notify.message().contains("nothing pending"),
            "notify: {}",
            st.notify.message(),
        );
    }

    #[test]
    fn wedge_flag_raises_sticky_banner_once_and_resets() {
        // #wedge: the server's FLAG_WEDGE edge raises the sticky banner exactly
        // once per episode; a keystroke dismisses it while the stall continues,
        // and only after the flag clears does a fresh episode re-raise it.
        let mut st = test_state(24, 80);
        let empty = |flags: u8, num: u64| ServerFrame {
            flags,
            caps: vec![],
            frame_num: num,
            input_ack: 0,
            echo_ack: 0,
            body: FrameBody::Empty,
        };
        // Flag rises -> sticky banner, latch set.
        process_frame(&mut st, &empty(sync::FLAG_WEDGE, 1));
        assert!(st.wedge_seen, "latch set on first FLAG_WEDGE");
        assert_eq!(st.notify.message(), WEDGE_BANNER);
        // A keystroke dismisses the banner; the latch stays (still stalled).
        let _ = process_user_input(&mut st, b"x", Instant::now());
        assert_eq!(st.notify.message(), "", "keystroke dismisses the banner");
        assert!(st.wedge_seen, "latch persists across a dismissal mid-episode");
        // Same flag still set on later frames: no re-raise mid-episode.
        process_frame(&mut st, &empty(sync::FLAG_WEDGE, 2));
        assert_eq!(st.notify.message(), "", "no re-raise while the flag stays set");
        // Flag clears -> latch resets.
        process_frame(&mut st, &empty(0, 3));
        assert!(!st.wedge_seen, "latch reset when FLAG_WEDGE clears");
        // A new episode re-raises the banner.
        process_frame(&mut st, &empty(sync::FLAG_WEDGE, 4));
        assert_eq!(st.notify.message(), WEDGE_BANNER, "a new episode re-raises");
    }

    #[test]
    fn wedge_debug_summary_reports_apply_stall_and_server_state() {
        // The on-screen line (#3): with an apply-stall pending and a CAP_DIAG
        // report in hand, it shows reack=yes and the far-side srv state, so the
        // user reads the wedge's cause without a second terminal.
        let mut st = test_state(24, 80);
        st.applied_num = 41;
        st.last_reack = Some((42, 41, FrameKind::Diff, vec![0u8; 8]));
        st.last_server_diag = Some(caps::ServerDiag {
            current_num: 43,
            acked_num: 41,
            term_gen: 90,
            outstanding: 2,
            pty_open: true,
            pid: 1234,
            agent: None,
        });
        let line = wedge_debug_summary(&st, 1000);
        assert!(line.contains("applied=41"), "{line}");
        assert!(line.contains("reack=yes"), "{line}");
        assert!(line.contains("srv=(pid=1234 num=43 acked=41 out=2 pty=1)"), "{line}");
    }

    #[test]
    fn wedge_debug_summary_server_state_off_without_diag_posture() {
        // No CAP_DIAG negotiated (default session, not a debug posture): the
        // far side is unavailable, reported as srv=off, and no apply-stall.
        let st = test_state(24, 80);
        let line = wedge_debug_summary(&st, 0);
        assert!(line.contains("reack=no"), "{line}");
        assert!(line.contains("srv=off"), "{line}");
    }

    #[test]
    fn apply_frame_stashes_reack_on_short_base_diff() {
        // A Diff whose base matches applied_num but whose prefix+suffix exceeds
        // the client's (shorter) applied_data -> apply_diff None -> ReackAndWait.
        // The body must be stashed for forensics. (Auto-capture file write is
        // suppressed here via the one-shot guard so the test does no I/O.)
        let mut st = test_state(24, 80);
        st.applied_num = 5;
        st.applied_data = b"PREFIX".to_vec(); // len 6 < prefix+suffix below
        st.forensic_captured = true; // suppress the auto-capture write
        let diff = sync::make_diff(b"PREFIX_oldmiddle_SUFFIX", b"PREFIX_newmiddle_SUFFIX");
        let frame = ServerFrame {
            flags: 0,
            caps: vec![],
            frame_num: 6,
            input_ack: 0,
            echo_ack: 0,
            body: FrameBody::Diff { base: 5, base_sum: None, diff },
        };
        assert!(apply_frame(&mut st, &frame), "reack re-acks (returns true)");
        assert_eq!(st.applied_num, 5, "model untouched on reack");
        let (num, base, kind, _) = st.last_reack.as_ref().expect("reack body stashed");
        assert_eq!((*num, *base), (6, 5));
        assert_eq!(*kind, FrameKind::Diff);
        assert_ne!(
            st.flags & sync::CLIENT_FLAG_RESYNC,
            0,
            "an apply-stall auto-escalates: request a Full keyframe (#90)",
        );
    }

    #[test]
    fn apply_frame_advance_clears_reack_latch() {
        let mut st = test_state(24, 80);
        st.last_reack = Some((9, 8, FrameKind::Diff, vec![1, 2, 3]));
        st.forensic_captured = true;
        // A Full keyframe advances and must clear the forensic latch so a later
        // wedge episode captures afresh.
        let frame = ServerFrame {
            flags: 0,
            caps: vec![],
            frame_num: 1,
            input_ack: 0,
            echo_ack: 0,
            body: FrameBody::Full(b"\x1b[2J\x1b[Hhi".to_vec()),
        };
        assert!(apply_frame(&mut st, &frame));
        assert!(st.last_reack.is_none(), "advance clears stale reack");
        assert!(!st.forensic_captured, "advance resets the one-shot guard");
    }

    /// posh#189: under ack-lag the server's next Diff is anchored at the
    /// last frame it saw acked, behind applied_num. With the base still in
    /// the retained history it applies (the diff from that base yields the
    /// server's current screen) — no RESYNC, no Full — and the applied dump
    /// is the diff's target. With the gate off, or a base we no longer hold,
    /// the strict rule (basemis + RESYNC) stands.
    #[test]
    fn retained_base_applies_an_ack_lag_diff() {
        let screen_a = b"\x1b[2J\x1b[Hprompt$ a".to_vec();
        let screen_b = b"\x1b[2J\x1b[Hprompt$ ab".to_vec();
        let screen_c = b"\x1b[2J\x1b[Hprompt$ abc".to_vec();
        let frame = |num: u64, base: u64, diff: Vec<u8>| ServerFrame {
            flags: 0,
            caps: vec![],
            frame_num: num,
            input_ack: 0,
            echo_ack: 0,
            body: FrameBody::Diff { base, base_sum: None, diff },
        };
        let mut st = test_state(24, 80);
        // Frame 1 (a Full) establishes base 1 and enters the history.
        assert!(apply_frame(
            &mut st,
            &ServerFrame {
                flags: 0,
                caps: vec![],
                frame_num: 1,
                input_ack: 0,
                echo_ack: 0,
                body: FrameBody::Full(screen_a.clone()),
            }
        ));
        assert_eq!(st.applied_num, 1);
        // Frame 2 diffs 1 → B (applies, applied_num 2), then frame 3 arrives
        // still anchored at 1 (the ack of 2 has not reached the server):
        // the ack-lag shape a lossy daemon produces on every burst.
        assert!(apply_frame(&mut st, &frame(2, 1, sync::make_diff(&screen_a, &screen_b))));
        assert_eq!(st.applied_num, 2);
        st.flags = 0;
        assert!(apply_frame(&mut st, &frame(3, 1, sync::make_diff(&screen_a, &screen_c))));
        assert_eq!(st.applied_num, 3, "the retained base 1 let frame 3 apply");
        assert_eq!(st.applied_data, screen_c, "the applied dump is the diff's target");
        assert_eq!(st.flags & sync::CLIENT_FLAG_RESYNC, 0, "no resync, no Full");
        assert_eq!(st.stats.apply_snapshot().base_history, 1);

        // A base that fell out of the history (or was never applied) keeps
        // the #95 rule: basemis + RESYNC.
        st.flags = 0;
        assert!(apply_frame(&mut st, &frame(4, 0, sync::make_diff(b"", &screen_c))));
        assert_eq!(st.applied_num, 3);
        assert_ne!(st.flags & sync::CLIENT_FLAG_RESYNC, 0);

        // Gate off: the same ack-lag Diff is rejected with a RESYNC.
        let mut off = test_state(24, 80);
        off.base_history_on = false;
        assert!(apply_frame(
            &mut off,
            &ServerFrame {
                flags: 0,
                caps: vec![],
                frame_num: 1,
                input_ack: 0,
                echo_ack: 0,
                body: FrameBody::Full(screen_a.clone()),
            }
        ));
        assert!(apply_frame(&mut off, &frame(2, 1, sync::make_diff(&screen_a, &screen_b))));
        off.flags = 0;
        assert!(apply_frame(&mut off, &frame(3, 1, sync::make_diff(&screen_a, &screen_c))));
        assert_eq!(off.applied_num, 2, "gate off: strict base rule");
        assert_ne!(off.flags & sync::CLIENT_FLAG_RESYNC, 0);
        assert!(off.base_history.is_empty(), "gate off retains nothing");
    }

    #[test]
    fn apply_frame_base_behind_applied_num_requests_resync() {
        // #95: a scrollback frame can leap applied_num past an unapplied visible
        // frame; the server then retransmits that (now stale) visible frame with
        // base < applied_num. A plain re-ack reports an applied_num whose visible
        // content we don't hold, so the server never falls back to a Full — and
        // this desync self-heals via neither reack nor base_sum. So a base BEHIND
        // applied_num must request a resync; a base AHEAD (we're merely behind and
        // a retransmit fixes it) must keep the passive re-ack.
        let mut st = test_state(24, 80);
        st.applied_num = 5;
        st.flags = 0;

        let behind = ServerFrame {
            flags: 0,
            caps: vec![],
            frame_num: 6,
            input_ack: 0,
            echo_ack: 0,
            body: FrameBody::Diff {
                base: 3,
                base_sum: None,
                diff: vec![0u8; 4],
            },
        };
        assert!(apply_frame(&mut st, &behind), "re-acks (returns true)");
        assert_eq!(st.applied_num, 5, "model untouched on base mismatch");
        assert_ne!(
            st.flags & sync::CLIENT_FLAG_RESYNC,
            0,
            "base behind applied_num (the #95 leap) requests a resync"
        );

        st.flags = 0;
        let ahead = ServerFrame {
            frame_num: 9,
            body: FrameBody::Diff {
                base: 7,
                base_sum: None,
                diff: vec![0u8; 4],
            },
            ..behind
        };
        assert!(apply_frame(&mut st, &ahead), "re-acks (returns true)");
        assert_eq!(
            st.flags & sync::CLIENT_FLAG_RESYNC,
            0,
            "base ahead of applied_num keeps the passive re-ack"
        );
    }

    #[test]
    fn apply_frame_base_sum_mismatch_resyncs_instead_of_applying() {
        // RFC 0006: a Diff whose base NUMBER matches applied_num but whose base
        // CHECKSUM does not (our applied_data diverged from the server's diff
        // base) must NOT be applied -- it would short-base wedge or silently
        // corrupt (#94). The client re-acks and requests a resync.
        let mut st = test_state(24, 80);
        let full = ServerFrame {
            flags: 0,
            caps: vec![],
            frame_num: 1,
            input_ack: 0,
            echo_ack: 0,
            body: FrameBody::Full(b"\x1b[2J\x1b[Hhello".to_vec()),
        };
        assert!(apply_frame(&mut st, &full));
        assert_eq!(st.applied_num, 1);
        let baseline = st.applied_data.clone();
        let diff = sync::make_diff(&baseline, b"\x1b[2J\x1b[Hhello world");

        // Matching base checksum: applies and advances, no resync.
        let good = ServerFrame {
            flags: 0,
            caps: vec![],
            frame_num: 2,
            input_ack: 0,
            echo_ack: 0,
            body: FrameBody::Diff {
                base: 1,
                base_sum: Some(sync::base_checksum(&baseline)),
                diff: diff.clone(),
            },
        };
        assert!(apply_frame(&mut st, &good));
        assert_eq!(st.applied_num, 2, "matching checksum applies");
        assert_eq!(
            st.flags & sync::CLIENT_FLAG_RESYNC,
            0,
            "no resync on a matching base",
        );

        // Divergent base checksum: must NOT apply; re-ack + resync.
        let wrong = sync::base_checksum(&st.applied_data).wrapping_add(1);
        let before_mismatch = st.stats.apply_snapshot().base_sum_mismatch;
        let bad = ServerFrame {
            flags: 0,
            caps: vec![],
            frame_num: 3,
            input_ack: 0,
            echo_ack: 0,
            body: FrameBody::Diff {
                base: 2,
                base_sum: Some(wrong),
                diff: diff.clone(),
            },
        };
        assert!(apply_frame(&mut st, &bad), "re-acks (returns true)");
        assert_eq!(st.applied_num, 2, "divergent base is not applied");
        assert_ne!(
            st.flags & sync::CLIENT_FLAG_RESYNC,
            0,
            "divergent base requests a resync",
        );
        assert!(
            st.stats.apply_snapshot().base_sum_mismatch > before_mismatch,
            "divergent base records a base-checksum mismatch",
        );
    }

    use crate::picker::{no_stack, stacked};

    /// The Commands palette with a stack top leads with *Back to <top>*
    /// (Ctrl-^ Enter = go back) and the switcher second; without one the
    /// switcher leads and no row is a Back. The heading handed to the
    /// renderer is the rtt / echo line, with the predecessor appended by
    /// `palette_view` only with a stack.
    #[test]
    fn palette_commands_lead_with_back_and_the_heading_names_the_predecessor() {
        let names = |v: &crate::picker::StackView| -> Vec<String> {
            palette_commands(false, true, false, false, false, v)
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|c| c["name"].as_str().map(String::from))
                .collect()
        };
        let with = names(&stacked("box:dev", 1));
        assert_eq!(with[0], "Back to box:dev", "{with:?}");
        assert_eq!(with[1], "Switch session…", "{with:?}");
        let without = names(&no_stack());
        assert_eq!(without[0], "Switch session…", "{without:?}");
        assert!(!without.iter().any(|n| n.starts_with("Back to")), "{without:?}");
        assert_eq!(with.len(), without.len() + 1);
        let bare = palette_heading(&no_stack(), 12.0, PredictionModel::Always, false);
        assert_eq!(bare, palette_title(12.0, PredictionModel::Always, false));
        assert_eq!(bare, "rtt 12ms · echo: always");
        assert_eq!(
            palette_heading(&stacked("me@box.example.com:dev", 3), 12.0, PredictionModel::Always, false),
            "rtt 12ms · echo: always · back: box:dev +2"
        );
    }

    #[test]
    fn palette_commands_includes_both_logging_scopes() {
        let cmds = palette_commands(false, true, false, false, false, &no_stack());
        let arr = cmds.as_array().expect("commands is an array");
        let names: Vec<&str> = arr.iter().filter_map(|c| c["name"].as_str()).collect();
        assert!(
            names.iter().any(|n| n.to_lowercase().contains("client debug logging")),
            "client logging missing: {names:?}"
        );
        assert!(
            names.iter().any(|n| n.to_lowercase().contains("server debug logging")),
            "server logging missing: {names:?}"
        );
        assert!(
            names.iter().any(|n| n.to_lowercase().contains("resync")),
            "resync command missing: {names:?}"
        );
        assert!(
            names.iter().any(|n| n.to_lowercase().contains("wedge forensics")),
            "forensics command missing: {names:?}"
        );
        assert!(
            names.iter().any(|n| n.to_lowercase().contains("wedge debug info")),
            "debug-info command missing: {names:?}"
        );
        assert!(
            names.iter().any(|n| n.to_lowercase().contains("controller (evolved")),
            "evolved controller command missing: {names:?}"
        );
        assert!(
            names.iter().any(|n| n.to_lowercase().contains("agent-forwarding")),
            "agent-forwarding debug command missing: {names:?}"
        );
        assert!(
            names.iter().any(|n| n.to_lowercase().contains("echo prediction stats")),
            "prediction-stats command missing: {names:?}"
        );
        assert!(
            names.iter().any(|n| n.to_lowercase().contains("connection health")),
            "connection-health command missing: {names:?}"
        );
        // posh#100 scroll-region optimization toggle, with a state-dependent
        // label (Disable when on, Enable when off).
        assert!(
            names.iter().any(|n| n.contains("Disable scroll-region optimization")),
            "scroll-opt disable command missing: {names:?}"
        );
        let off: Vec<String> = palette_commands(false, false, true, false, false, &stacked("box:dev", 1))
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| c["name"].as_str().map(String::from))
            .collect();
        // Stacked switching: *Back* is the FIRST row, only while the stack
        // has a top, and names it.
        assert_eq!(off[0], "Back to box:dev", "{off:?}");
        assert!(!names.iter().any(|n| n.starts_with("Back to")), "{names:?}");
        assert_eq!(off.len(), names.len() + 1);
        assert!(
            off.iter().any(|n| n == "Enable scroll-region optimization"),
            "scroll-opt enable command missing when off: {off:?}"
        );
        // The live debug banner toggle reads its state too.
        assert!(names.contains(&"Show live debug banner"), "{names:?}");
        assert!(off.iter().any(|n| n == "Hide live debug banner"), "{off:?}");
        // FDR 0016: the switcher leads the list.
        assert_eq!(names.first().copied(), Some("Switch session…"), "{names:?}");
        assert_eq!(arr.len(), 25, "expected 25 commands, got {names:?}");
    }

    #[test]
    fn dispatch_linkinfo_is_local_and_reports_liveness_fields() {
        // The "Show connection health" command is client-local (no wire send)
        // and surfaces the transport-liveness fields behind the disconnect
        // banner. Record two frame arrivals with a banner-tripping gap so the
        // summary reflects a real late-gap, not a fresh session's zeros.
        let raw = pty_raw_mode();
        let mut st = test_state(24, 80);
        // Use nonzero arrival timestamps: 0 is the recorder's "no prior frame"
        // sentinel (now_ms() is monotonic-from-a-base and never 0 for a live
        // frame), so the first real arrival must be > 0 to seed the baseline.
        let t0 = 1_000;
        st.stats.record_frame_arrival(t0);
        st.stats
            .record_frame_arrival(t0 + display::SERVER_LATE_AFTER + 1);
        st.stats.record_frame_empty();
        let send = dispatch_palette_action(&mut st, &raw, "session.linkinfo", &json!({}), 0);
        assert!(!send, "connection health is client-local, no wire send");
        let summary = link_debug_summary(&st, t0 + display::SERVER_LATE_AFTER + 1);
        assert!(summary.contains("link:"), "{summary}");
        assert!(summary.contains("heartbeats=1"), "{summary}");
        assert!(summary.contains("late_gaps=1"), "{summary}");
        assert!(
            summary.contains(&format!("banner>{}ms", display::SERVER_LATE_AFTER)),
            "{summary}"
        );
    }

    #[test]
    fn dispatch_predictinfo_is_local_and_reports_inactive_evolution() {
        // The "Show echo prediction stats" command is client-local (no wire
        // send). Under the default adaptive model there is no evolution loop,
        // and the summary must say so rather than showing zeros.
        let raw = pty_raw_mode();
        let mut st = test_state(24, 80);
        let send = dispatch_palette_action(&mut st, &raw, "session.predictinfo", &json!({}), 0);
        assert!(!send, "prediction stats are client-local, no wire send");
        let summary = predict_debug_summary(&st);
        assert!(summary.contains("outcomes:"), "{summary}");
        assert!(summary.contains("evolution: inactive"), "{summary}");
    }

    #[test]
    fn predict_debug_summary_reports_the_gp_evolution_state() {
        // With the evolved controller selected, the summary carries the
        // evolution gauges (RFC 0007): generations, the §7.1 display decision
        // (a fresh controller sits on the adaptive shadow floor), and the
        // champion hyphence-doc record (none written yet).
        let mut st = test_state(24, 80);
        apply_echo_model(&mut st, PredictionModel::Controller, 0);
        let summary = predict_debug_summary(&st);
        // Spelled the user-facing way (`controller`, the Echo: label), the
        // same word the RFC 0014 client line's `echo=` carries.
        assert!(summary.contains("echo model: controller"), "{summary}");
        assert!(summary.contains(" echo=controller "), "{summary}");
        assert!(summary.contains("evolution: gen=0"), "{summary}");
        assert!(summary.contains("shadow (adaptive floor)"), "{summary}");
        assert!(
            summary.contains("champion doc: (none written yet)"),
            "{summary}"
        );
    }

    #[test]
    fn about_summary_reports_gates_mode_and_version() {
        let st = test_state(24, 80);
        let s = about_summary(&st);
        assert!(s.contains(concat!("posh ", env!("POSH_BUILD"))), "{s}");
        assert!(s.contains("mode: per-invocation connection (baseline)"), "{s}");
        for gate in [
            "POSH_MUX=",
            "POSH_MUX_SESSIONS=",
            "POSH_PACED=",
            "POSH_CHANNELS=",
            "POSH_CONGESTION=",
            "POSH_RELAY=",
        ] {
            assert!(s.contains(gate), "{gate} missing from {s}");
        }
        // Every row names its source so "is my env var live?" is readable.
        assert!(
            s.matches("(env=").count() + s.matches("(default)").count() >= 6,
            "{s}"
        );
        // The remote section is present even before any ident arrives.
        assert!(s.contains("remote: unknown"), "{s}");
        let raw = pty_raw_mode();
        let mut st = st;
        let send = dispatch_palette_action(&mut st, &raw, "session.aboutinfo", &json!({}), 0);
        assert!(
            send,
            "about arms the RFC 0013 state window and asks to send promptly"
        );
        assert_eq!(st.state_request_until, STATE_REQUEST_WINDOW_MS);
    }

    /// posh#168: gate on but riding UDP is called out with the recorded
    /// fallback reason; with the gate off there is no mismatch to report.
    #[test]
    fn about_summary_flags_a_mux_session_fallback_with_its_reason() {
        let mut st = test_state(24, 80);
        let reason = "mux session closed before establishing: refused";
        st.mux_fallback = Some(reason.to_string());
        assert_eq!(
            mux_sessions_mismatch(true, &st),
            Some(format!("mux sessions: requested but riding UDP ({reason})")),
        );
        assert_eq!(mux_sessions_mismatch(false, &st), None);
        st.mux_fallback = None;
        assert_eq!(
            mux_sessions_mismatch(true, &st).as_deref(),
            Some("mux sessions: requested but riding UDP (not attempted by this invocation)"),
        );
        st.mux_fallback = Some(reason.to_string());
        let requested = crate::remote::mux::mux_selected() && crate::remote::mux::mux_sessions_selected();
        assert_eq!(about_summary(&st).contains(reason), requested, "{}", about_summary(&st));
    }

    #[test]
    fn introspection_requests_ride_until_satisfied_and_on_demand() {
        let mut st = test_state(24, 80);
        // Fresh state: the ident request rides; state only on demand.
        let out = outgoing_caps(&mut st);
        assert!(caps::find(&out, caps::CAP_SERVER_IDENT).is_some());
        assert!(caps::find(&out, caps::CAP_SERVER_STATE).is_none());
        // Ident held: the request stops (zero steady-state cost).
        st.server_ident = Some(caps::ServerIdent {
            version: "0.0.0".into(),
            git_sha: "abcdef0".into(),
            pid: 1,
            start_unix_ms: 0,
        });
        let out = outgoing_caps(&mut st);
        assert!(caps::find(&out, caps::CAP_SERVER_IDENT).is_none());
        // A pending resync drops the held ident and re-requests — the server
        // behind this address may have been replaced.
        st.flags |= sync::CLIENT_FLAG_RESYNC;
        let out = outgoing_caps(&mut st);
        assert!(st.server_ident.is_none());
        assert!(caps::find(&out, caps::CAP_SERVER_IDENT).is_some());
        st.flags = 0;
        // The armed window advertises the state request; disarming stops it.
        st.state_request_until = u64::MAX;
        let out = outgoing_caps(&mut st);
        assert!(caps::find(&out, caps::CAP_SERVER_STATE).is_some());
        st.state_request_until = 0;
        let out = outgoing_caps(&mut st);
        assert!(caps::find(&out, caps::CAP_SERVER_STATE).is_none());
    }

    #[test]
    fn agent_debug_summary_reports_off_then_on_state() {
        let mut st = test_state(24, 80);
        assert!(
            agent_debug_summary(&st).contains("off"),
            "no agent configured => off"
        );
        st.agent = Some(crate::remote::agent::AgentClient::new("/tmp/agent.sock".into()));
        st.agent_seen = true;
        let s = agent_debug_summary(&st);
        assert!(s.contains("agent-fwd: on"), "summary: {s}");
        assert!(s.contains("peer-advertised=yes"), "summary: {s}");
        assert!(s.contains("/tmp/agent.sock"), "summary: {s}");
        // Server line present; with no diag received yet it reads "not yet".
        assert!(s.contains("server: (state not yet received)"), "summary: {s}");

        // Once a server agent-diag arrives, the server line shows that state.
        st.last_server_diag = Some(caps::ServerDiag {
            current_num: 5,
            acked_num: 4,
            term_gen: 10,
            outstanding: 1,
            pty_open: true,
            pid: 555,
            agent: Some(caps::AgentDiag {
                live_channels: 2,
                next_channel_id: 3,
                symlink_ok: true,
                // 1500 emitted for 1000 distinct: 500 bytes of the unacked tail
                // re-sent, the posh#142 cost.
                bytes_sent: 1500,
                bytes_queued: 1000,
            }),
        });
        let s = agent_debug_summary(&st);
        assert!(s.contains("server: endpoint=up"), "summary: {s}");
        assert!(s.contains("channels=2"), "summary: {s}");
        assert!(s.contains("next_chan=3"), "summary: {s}");
        assert!(s.contains("symlink=ok"), "summary: {s}");
    }

    #[test]
    fn dispatch_server_logging_sets_one_shot_wire_flag() {
        // logging.set scope=server requests the toggle over the wire (#3): an
        // idempotent one-shot flag, not a client-local change.
        let raw = pty_raw_mode();

        let mut on = test_state(24, 80);
        let send = dispatch_palette_action(
            &mut on,
            &raw,
            "logging.set",
            &json!({ "scope": "server", "enabled": true }),
            0,
        );
        assert!(send, "server-logging toggle sends promptly");
        assert_ne!(on.flags & sync::CLIENT_FLAG_LOG_ON, 0, "LOG_ON set");
        assert_eq!(on.flags & sync::CLIENT_FLAG_LOG_OFF, 0);

        let mut off = test_state(24, 80);
        dispatch_palette_action(
            &mut off,
            &raw,
            "logging.set",
            &json!({ "scope": "server", "enabled": false }),
            0,
        );
        assert_ne!(off.flags & sync::CLIENT_FLAG_LOG_OFF, 0, "LOG_OFF set");
        assert_eq!(off.flags & sync::CLIENT_FLAG_LOG_ON, 0);
    }

    /// RFC 0011 §7: the retired agent capability ids 6/7/8 MUST NOT be sent
    /// on enveloped connections — agent traffic rides its own `agent`-kind
    /// channels there. The same state on a BASELINE connection keeps
    /// advertising them (the FDR 0004 path is untouched).
    #[test]
    fn enveloped_outgoing_caps_carry_no_retired_agent_cap_ids() {
        use crate::remote::sync::{AgentRecord, RecordKind};
        let mut st = test_state(24, 80);
        st.agent = Some(crate::remote::agent::AgentClient::new(
            "/tmp/posh-noretired-client.sock".into(),
        ));
        // The state in which the baseline path emits ALL THREE ids: the peer
        // has advertised back, and agent bytes are pending.
        st.agent_seen = true;
        st.agent_stream.send(&AgentRecord {
            channel: 1,
            kind: RecordKind::Data,
            payload: b"agent bytes".to_vec(),
        });

        let baseline = outgoing_caps(&mut st);
        for id in [
            caps::CAP_AGENT_FORWARD,
            caps::CAP_AGENT_DATA,
            caps::CAP_AGENT_ACK,
        ] {
            assert!(
                caps::find(&baseline, id).is_some(),
                "baseline must keep the FDR 0004 carriage (id {id})"
            );
        }

        st.enveloped = true;
        let enveloped = outgoing_caps(&mut st);
        for id in [
            caps::CAP_AGENT_FORWARD,
            caps::CAP_AGENT_DATA,
            caps::CAP_AGENT_ACK,
        ] {
            assert!(
                caps::find(&enveloped, id).is_none(),
                "retired cap id {id} rode an enveloped client message (RFC 0011 §7)"
            );
        }
    }

    // Integration of the agent-use notice (#96) with consume_agent_caps: a
    // server frame carrying an OPEN record must surface the rate-limited
    // banner via the NotificationEngine. Exercises the real hook, not just the
    // AgentNotice unit.
    #[test]
    fn consume_agent_caps_shows_notice_on_channel_open() {
        use crate::remote::agent::{AgentClient, AgentNotice};
        use crate::remote::sync::{AgentRecord, AgentStream, RecordKind};
        use std::os::unix::net::UnixListener;
        use std::path::PathBuf;

        // A fake local agent so the proxy's OPEN connect succeeds.
        let sock = PathBuf::from(format!("/tmp/posh-notice-test-{}.sock", std::process::id()));
        std::fs::remove_file(&sock).ok();
        let _listener = UnixListener::bind(&sock).unwrap();

        let mut st = test_state(24, 80);
        st.agent = Some(AgentClient::new(sock.clone()));
        st.agent_notice = Some(AgentNotice::new(false, "box"));

        // Build the server's agent caps the way the server would: frame an OPEN
        // plus the channel's first REQUEST onto an AgentStream and encode its
        // pending bytes as AGENT_DATA. The request is what triggers the notice —
        // an OPEN alone carries no intent and must stay silent (posh#147), which
        // `open_without_a_request_is_not_reported_as_agent_use` covers.
        let mut server_stream = AgentStream::new();
        server_stream.send(&AgentRecord {
            channel: 1,
            kind: RecordKind::Open,
            payload: Vec::new(),
        });
        // SSH agent wire: [u32 BE len][type]. 13 = SSH_AGENTC_SIGN_REQUEST.
        server_stream.send(&AgentRecord {
            channel: 1,
            kind: RecordKind::Data,
            payload: vec![0, 0, 0, 5, 13],
        });
        let mut server_caps = vec![caps::Cap {
            id: caps::CAP_AGENT_FORWARD,
            payload: vec![],
        }];
        server_caps.extend(caps::encode_agent_data(
            server_stream.send_base(),
            server_stream.pending(),
        ));

        let frame = ServerFrame {
            flags: 0,
            caps: caps::own_table(&server_caps),
            frame_num: 0,
            input_ack: 0,
            echo_ack: 0,
            body: FrameBody::Empty,
        };
        consume_agent_caps(&mut st, &frame);

        let msg = st.notify.message();
        assert!(
            msg.contains("box") && msg.contains("SIGNED"),
            "expected a signature notice naming the host, got {msg:?}"
        );
        std::fs::remove_file(&sock).ok();
    }

    // posh#147, at the level that actually protects the user. A channel OPEN
    // carries no intent — it says a connection was made to the forwarded socket,
    // not that anything asked for a key. Reporting it as agent use is what let a
    // liveness probe masquerade as a `git push`, and what saturated the notice's
    // rate limit so REAL uses went unannounced. An open with no request must be
    // silent.
    #[test]
    fn open_without_a_request_is_not_reported_as_agent_use() {
        use crate::remote::agent::{AgentClient, AgentNotice};
        use crate::remote::sync::{AgentRecord, AgentStream, RecordKind};
        use std::os::unix::net::UnixListener;
        use std::path::PathBuf;

        let sock = PathBuf::from(format!("/tmp/posh-notice-silent-{}.sock", std::process::id()));
        std::fs::remove_file(&sock).ok();
        let _listener = UnixListener::bind(&sock).unwrap();

        let mut st = test_state(24, 80);
        st.agent = Some(AgentClient::new(sock.clone()));
        st.agent_notice = Some(AgentNotice::new(false, "box"));

        // An OPEN and nothing else — exactly what the #147 probe produced.
        let mut server_stream = AgentStream::new();
        server_stream.send(&AgentRecord {
            channel: 1,
            kind: RecordKind::Open,
            payload: Vec::new(),
        });
        let mut server_caps = vec![caps::Cap {
            id: caps::CAP_AGENT_FORWARD,
            payload: vec![],
        }];
        server_caps.extend(caps::encode_agent_data(
            server_stream.send_base(),
            server_stream.pending(),
        ));

        let frame = ServerFrame {
            flags: 0,
            caps: caps::own_table(&server_caps),
            frame_num: 0,
            input_ack: 0,
            echo_ack: 0,
            body: FrameBody::Empty,
        };
        consume_agent_caps(&mut st, &frame);

        assert_eq!(
            st.notify.message(),
            "",
            "an open with no request must not be reported as agent use (posh#147)"
        );
        std::fs::remove_file(&sock).ok();
    }

    // `set_message` replaces rather than queues, so within one frame the LAST
    // notice wins the banner. A routine key listing must not be the thing that
    // wins when the same frame also carried a signature — listings are constant
    // traffic, so the most important notice would be the most likely to be lost.
    #[test]
    fn a_listing_in_the_same_frame_does_not_overwrite_a_signature_banner() {
        use crate::remote::agent::{AgentClient, AgentNotice};
        use crate::remote::sync::{AgentRecord, AgentStream, RecordKind};
        use std::os::unix::net::UnixListener;
        use std::path::PathBuf;

        let sock = PathBuf::from(format!("/tmp/posh-notice-order-{}.sock", std::process::id()));
        std::fs::remove_file(&sock).ok();
        let _listener = UnixListener::bind(&sock).unwrap();

        let mut st = test_state(24, 80);
        st.agent = Some(AgentClient::new(sock.clone()));
        st.agent_notice = Some(AgentNotice::new(false, "box"));

        // One frame: a SIGN_REQUEST (13) then a REQUEST_IDENTITIES (11) — the
        // order that loses the signature if notices fire as they arrive.
        let mut server_stream = AgentStream::new();
        server_stream.send(&AgentRecord {
            channel: 1,
            kind: RecordKind::Open,
            payload: Vec::new(),
        });
        server_stream.send(&AgentRecord {
            channel: 1,
            kind: RecordKind::Data,
            payload: vec![0, 0, 0, 1, 13, 0, 0, 0, 1, 11],
        });
        let mut server_caps = vec![caps::Cap {
            id: caps::CAP_AGENT_FORWARD,
            payload: vec![],
        }];
        server_caps.extend(caps::encode_agent_data(
            server_stream.send_base(),
            server_stream.pending(),
        ));

        let frame = ServerFrame {
            flags: 0,
            caps: caps::own_table(&server_caps),
            frame_num: 0,
            input_ack: 0,
            echo_ack: 0,
            body: FrameBody::Empty,
        };
        consume_agent_caps(&mut st, &frame);

        let msg = st.notify.message();
        assert!(
            msg.contains("SIGNED"),
            "the signature must win the banner over a same-frame listing, got {msg:?}"
        );
        std::fs::remove_file(&sock).ok();
    }

    /// RFC 0014 §7 coverage on the palette surface: "Show echo prediction
    /// stats" renders every registered client field, from the same struct
    /// the wire entry encodes.
    #[test]
    fn predict_debug_summary_covers_every_introspection_field() {
        let st = test_state(24, 80);
        let s = predict_debug_summary(&st);
        for key in introspect::CLIENT_FIELDS {
            assert!(s.contains(&format!(" {key}=")), "missing {key}= in:\n{s}");
        }
        // test_state pins `never` with the gate untouched: not governing,
        // not the palette ⇒ an env pin (RFC 0014 §2.3 derivation).
        let ci = client_introspection(&st);
        assert_eq!(ci.echo_model, EchoModel::Never);
        assert!(!ci.control.governing);
        assert!(!ci.control.pinned_palette);
        assert_eq!(ci.srtt_ms, None, "no sample yet must not read as a measurement");
        // The wire entry and the palette line agree byte-for-byte on the model.
        let cap = introspect::encode_client_state(&ci);
        assert_eq!(introspect::decode_client_state(&cap.payload).unwrap(), ci);
    }

    /// RFC 0014 §1.2/§2.5 cadence: both entries on the first message; neither
    /// on an immediate repeat; state again at the heartbeat; state again on a
    /// non-counter change (rate-floored); both again on a resync; identity
    /// again at its slow cadence.
    #[test]
    fn client_introspection_caps_follow_the_unsolicited_cadence() {
        let mut st = test_state(24, 80);
        let ids = |caps: &[caps::Cap]| caps.iter().map(|c| c.id).collect::<Vec<_>>();
        assert_eq!(
            ids(&client_introspection_caps(&mut st, 1_000, false)),
            vec![caps::CAP_CLIENT_IDENT, caps::CAP_CLIENT_STATE]
        );
        assert!(client_introspection_caps(&mut st, 1_500, false).is_empty());
        // A change inside the 1 s floor waits; past it, it sends.
        st.echo_on = true;
        assert!(client_introspection_caps(&mut st, 1_900, false).is_empty());
        assert_eq!(
            ids(&client_introspection_caps(&mut st, 2_100, false)),
            vec![caps::CAP_CLIENT_STATE]
        );
        // Heartbeat with nothing changed.
        assert!(client_introspection_caps(&mut st, 6_000, false).is_empty());
        assert_eq!(
            ids(&client_introspection_caps(&mut st, 7_200, false)),
            vec![caps::CAP_CLIENT_STATE]
        );
        // Resync re-sends both regardless of cadence.
        assert_eq!(
            ids(&client_introspection_caps(&mut st, 7_300, true)),
            vec![caps::CAP_CLIENT_IDENT, caps::CAP_CLIENT_STATE]
        );
        // Identity rides again at its own slow cadence.
        assert_eq!(
            ids(&client_introspection_caps(&mut st, 7_300 + IDENT_RESEND_MS, false)),
            vec![caps::CAP_CLIENT_IDENT, caps::CAP_CLIENT_STATE]
        );
    }

    /// A palette `Echo:` choice is reported as a palette pin; `adaptive`
    /// re-arms governance and clears it (RFC 0014 §2.3).
    #[test]
    fn palette_echo_choice_is_reported_as_a_palette_pin() {
        let raw = pty_raw_mode();
        let mut st = test_state(3, 30);
        dispatch_palette_action(&mut st, &raw, "echo.set", &json!({ "model": "optimistic" }), 0);
        let ci = client_introspection(&st);
        assert_eq!(ci.echo_model, EchoModel::Optimistic);
        assert_eq!(ci.control.name(), if predict::escalation_selected() { "pinned-palette" } else { "gate-off" });
        dispatch_palette_action(&mut st, &raw, "echo.set", &json!({ "model": "adaptive" }), 0);
        let ci = client_introspection(&st);
        assert_eq!(ci.echo_model, EchoModel::Adaptive);
        assert!(!ci.control.pinned_palette);
    }

    /// ClientState over a throwaway loopback connection, for unit tests
    /// of frame application and composition.
    fn test_state(rows: u16, cols: u16) -> ClientState {
        let key = Key::random();
        let conn = Connection::client("127.0.0.1:9".parse().unwrap(), &key).unwrap();
        ClientState {
            wire: Wire::Udp(Box::new(conn)),
            fragmenter: Fragmenter::new(),
            enveloped: false,
            outbox: InputOutbox::new(),
            rows,
            cols,
            flags: 0,
            last_send: 0,
            last_heard: 0,
            applied_num: 0,
            applied_data: Vec::new(),
            server_term: Terminal::with_scrollback(rows, cols, 0),
            scrollback: ScrollbackRing::new(SCROLLBACK_RING_DEPTH),
            suppress_scrollback_once: false,
            sb2_epoch: None,
            sb2_rows: 0,
            sb2_extent: None,
            sb2_held: sync::HeldRows::default(),
            last_drawn: Snapshot::blank(rows, cols),
            initialized: false,
            last_wheel: false,
            predict: predict::build(PredictionModel::Never, RenderStyle::Replace, false).0,
            renderer: predict::build(PredictionModel::Never, RenderStyle::Replace, false).1,
            predict_model: PredictionModel::Never,
            predict_render: RenderStyle::Replace,
            echo_escalation: predict::EchoEscalation::new(false),
            last_render: predict::RenderOutcome::default(),
            last_metrics: predict::MetricVector::unavailable(),
            remote_metrics: [f64::NAN; caps::METRICS_FIELDS],
            predict_overwrite: false,
            notify: NotificationEngine::new(0),
            grab_mouse: GrabMouse::Off,
            mouse_filter: MouseFilter::default(),
            palette_keys: PaletteKeyNormalizer::default(),
            quit_pending: false,
            shutdown_requested: false,
            shutdown_requested_at: 0,
            shutdown_seen: false,
            exit_status: 0,
        exit_cause: None,
            last_render_state: (u64::MAX, u64::MAX),
            last_render_overlays: false,
            last_painted_gen: 0,
            last_skip_log_gen: u64::MAX,
            scroll_offset: 0,
            last_scroll_state: None,
            echo_on: false,
            server_log_on: false,
            scroll_opt: true,
            input_sent: VecDeque::new(),
            framesync: framesync::FrameSync::DumpDiff,
            paced: true,
            applier: Box::new(framesync::DumpDiff),
            stats: Stats::new(),
            paint_pending: None,
            session_activity: None,
            session_kind: SessionKind::Unknown,
            push_offered: false,
            pending_push: None,
            debug_banner: false,
            banner: DebugBanner::default(),
            palette: None,
            pop_notice_banner: None,
            establish: None,
            record: None,
            last_reack: None,
            forensic_captured: false,
            base_history: Vec::new(),
            base_history_on: true,
            want_server_diag: false,
            last_server_diag: None,
            last_server_diag_at: 0,
            server_ident: None,
            state_request_until: 0,
            agent: None,
            agent_stream: sync::AgentStream::new(),
            agent_seen: false,
            agent_mux: None,
            agent_notice: None,
            wedge_seen: false,
            echo_pinned_palette: false,
            ident_sent_at: 0,
            state_sent: None,
            start_unix_ms: 0,
            mux_fallback: None,
        }
    }

    // Faithful reproduction harness for the apply-stall wedge (#2/#90). Drives a
    // REAL server_loop over loopback UDP with a shell that floods content +
    // frequent OSC 2 title changes (the suspected trigger), applies frames
    // through the REAL apply_frame, and induces packet loss at the client app
    // layer so the server's retransmit + diff-base management is exercised.
    //
    // The invariant: in a correct system the server always diffs against the
    // frame the client acked, so base == applied_num and apply_diff never
    // returns None. A nonzero `reack` (the SHORT_BASE apply-stall) means the
    // wedge reproduced -- we panic with the captured forensic fields.
    //
    // #[ignore] so it stays OUT of the merge gate (real PTY + threads + UDP +
    // an 8s run); invoke explicitly: `cargo test -p posh -- --ignored wedge_repro`.
    #[test]
    #[ignore = "apply-stall reproduction harness; run with --ignored"]
    fn wedge_repro_server_loop_with_loss_and_titles() {
        let key = Key::random();
        let (server_conn, port) = Connection::server((62300, 62399), &key, Family::Inet).unwrap();
        // Pace output with a busy inner loop so the screen keeps changing across
        // the whole run (a raw flood finishes in <1s on loopback and the server
        // then goes quiet, starving the harness). Frequent OSC 2 title changes
        // are the suspected trigger.
        let script = "i=0; while [ $i -lt 100000 ]; do \
                      printf '\\033]2;ttl-%d\\007line %d: the quick brown fox jumps over\\r\\n' $i $i; \
                      j=0; while [ $j -lt 250 ]; do j=$((j+1)); done; \
                      i=$((i+1)); done; sleep 30";
        let cmd: Vec<String> = vec!["/bin/sh".into(), "-c".into(), script.into()];
        let child = crate::pty::spawn_shell(Some(&cmd), 24, 80, &[], None).unwrap();
        util::set_nonblocking(child.master).unwrap();
        let server = std::thread::spawn(move || {
            crate::remote::server::server_loop(server_conn, child, 24, 80, None, false)
        });

        let addr = format!("127.0.0.1:{port}").parse().unwrap();
        let mut conn = Connection::client(addr, &key).unwrap();
        let mut fragmenter = Fragmenter::new();
        let mut assembly = FragmentAssembly::new();
        let mut st = test_state(24, 80);

        // Deterministic loss PRNG so a reproduction is replayable.
        let mut seed = 0xdead_beef_cafe_f00du64;
        let mut roll = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 40) % 100
        };
        const DROP_PCT: u64 = 35;

        let deadline = now_ms() + 8_000;
        let mut frames_applied = 0u64;
        let mut rows_not_received = 0u64;
        let mut jumps_unmarked = 0usize;
        let mut held_drains = 0usize;
        while now_ms() < deadline {
            // Advertise the real caps so the server interleaves scrollback with
            // visible frames — historically (#95) the wedge ingredient: a v1
            // scrollback frame advanced applied_num past an unapplied visible
            // frame -> stale visible baseline -> apply-stall. Under RFC 0009
            // the client advertises SCROLLBACK2, the server delivers rows as a
            // cumulative offset stream outside the frame sequence, and the
            // leap is impossible by construction — this harness now validates
            // exactly that (§4), plus the v2 accumulation under 35% loss.
            let caps = outgoing_caps(&mut st);
            let msg = ClientMessage {
                flags: st.flags,
                caps,
                acked_frame: st.applied_num,
                rows: 24,
                cols: 80,
                input_base: 0,
                input: Vec::new(),
            };
            st.flags &= !sync::CLIENT_FLAG_RESYNC; // one-shot, like the real client
            for frag in fragmenter.make_fragments(&msg.encode(), sync::FRAGMENT_CONTENTS_MAX) {
                conn.send(&frag.to_bytes()).unwrap();
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
            loop {
                match conn.recv() {
                    Ok(Some(payload)) => {
                        let Ok(frag) = sync::Fragment::from_bytes(&payload) else {
                            continue;
                        };
                        let Some(assembled) = assembly.add(frag) else {
                            continue;
                        };
                        let Ok(frame) = ServerFrame::decode(&assembled) else {
                            continue;
                        };
                        if roll() < DROP_PCT {
                            continue; // induced packet loss: never reaches apply
                        }
                        // Capture pre-apply state so the reacking frame is fully
                        // described (the drain would otherwise clear last_reack).
                        let before = st.stats.apply_snapshot().reack;
                        let pre_num = st.applied_num;
                        let pre_len = st.applied_data.len();
                        let desc = match &frame.body {
                            FrameBody::Full(b) => format!("Full(len={})", b.len()),
                            FrameBody::Diff { base, diff, .. } => {
                                format!("Diff(base={base}, difflen={})", diff.len())
                            }
                            FrameBody::Morph { base, escapes, .. } => {
                                format!("Morph(base={base}, len={})", escapes.len())
                            }
                            FrameBody::Scrollback { base, rows } => {
                                format!("Scrollback(base={base}, rows={})", rows.len())
                            }
                            FrameBody::Scrollback2 {
                                epoch,
                                row_offset,
                                rows,
                            } => format!(
                                "Scrollback2(epoch={epoch}, off={row_offset}, rows={})",
                                rows.len()
                            ),
                            FrameBody::Empty => "Empty".to_string(),
                        };
                        // The full frame path (not bare apply_frame): v2 epoch
                        // adoption rides the frame's SCROLLBACK2 ack cap.
                        let pre_sb2 = (st.sb2_epoch, st.sb2_rows, st.scrollback.appended());
                        let pre_held = st.sb2_held.rows();
                        process_frame(&mut st, &frame);
                        frames_applied += 1;
                        if st.sb2_held.rows() < pre_held && st.sb2_epoch == pre_sb2.0 {
                            held_drains += 1;
                        }
                        // posh#225 Stage 4: rows the count passed without
                        // appending were labelled not received. With
                        // server_loop's extent in hand that happens only at
                        // its floor (§3.1); with none it is the legacy
                        // accepted jump — a lost body taken for eviction,
                        // the seam this stage removes. server_loop sends the
                        // extent beside every id-10 entry, so none may occur.
                        if st.sb2_epoch == pre_sb2.0 {
                            let labelled =
                                (st.sb2_rows - pre_sb2.1) - (st.scrollback.appended() - pre_sb2.2);
                            rows_not_received += labelled;
                            if labelled > 0 && st.sb2_extent.is_none() {
                                jumps_unmarked += 1;
                            }
                        }
                        if st.stats.apply_snapshot().reack > before {
                            let ps = if let FrameBody::Diff { diff, .. } = &frame.body {
                                if diff.len() >= 8 {
                                    let p = u32::from_le_bytes(diff[0..4].try_into().unwrap());
                                    let s = u32::from_le_bytes(diff[4..8].try_into().unwrap());
                                    format!(" prefix={p} suffix={s} (sum={})", p as u64 + s as u64)
                                } else {
                                    String::new()
                                }
                            } else {
                                String::new()
                            };
                            panic!(
                                "WEDGE REPRODUCED at frame#{} body={desc}: \
                                 pre-apply applied_num={pre_num} applied_len={pre_len}{ps} \
                                 (after {frames_applied} applies)",
                                frame.frame_num,
                            );
                        }
                    }
                    Ok(None) => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
        }

        // Wind the server down (bounded; detach rather than hang if it resists).
        let shutdown_deadline = now_ms() + 5_000;
        let mut server_done = false;
        while now_ms() < shutdown_deadline && !server_done {
            let q = ClientMessage {
                flags: sync::CLIENT_FLAG_SHUTDOWN,
                caps: vec![],
                acked_frame: st.applied_num,
                rows: 24,
                cols: 80,
                input_base: 0,
                input: Vec::new(),
            };
            for frag in fragmenter.make_fragments(&q.encode(), sync::FRAGMENT_CONTENTS_MAX) {
                let _ = conn.send(&frag.to_bytes());
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
            while let Ok(Some(payload)) = conn.recv() {
                if let Ok(frag) = sync::Fragment::from_bytes(&payload) {
                    if let Some(asm) = assembly.add(frag) {
                        if let Ok(frame) = ServerFrame::decode(&asm) {
                            if frame.flags & sync::FLAG_SHUTDOWN != 0 {
                                server_done = true;
                            }
                        }
                    }
                }
            }
        }
        if server_done {
            let _ = server.join();
        } else {
            eprintln!("harness: server did not wind down in time; detaching its thread");
        }

        assert!(frames_applied > 0, "transport never connected (0 frames applied)");
        // RFC 0006 corruption detector (#94): with #95 + #7 the diff base never
        // diverges, so the base checksum never mismatches. A nonzero count means a
        // base divergence was caught -- the exact condition that, unchecked,
        // short-base wedges (#90) or silently corrupts the screen (#94). This
        // catches a divergence even when apply_diff would have returned Some
        // (garbage), which the reack assertion alone cannot.
        let bsm = st.stats.apply_snapshot().base_sum_mismatch;
        assert_eq!(
            bsm, 0,
            "base divergence detected ({bsm}x): the client's diff base diverged \
             from the server's (would corrupt or wedge without the RFC 0006 checksum)"
        );
        // RFC 0009: the v2 stream must actually have engaged (epoch adopted from
        // the server's SCROLLBACK2 ack) and delivered the flood's history rows —
        // guarding against the harness silently degrading to visible-only and
        // vacuously passing the wedge assertions.
        assert!(
            st.sb2_epoch.is_some(),
            "SCROLLBACK2 never negotiated: the harness is not exercising v2"
        );
        assert!(
            st.sb2_rows > 0,
            "no v2 scrollback rows accepted despite a scrolling flood"
        );
        // posh#225 Stage 4 (RFC 0009 §3.1): server_loop's half — it reports
        // its extent to a viewport that asks, so under 35% loss a lost body
        // is held for the resend, never accepted as a jump.
        assert!(st.sb2_extent.is_some(), "the extent never engaged");
        assert_eq!(
            jumps_unmarked, 0,
            "a forward jump was accepted with no extent in hand (loss taken for eviction)"
        );
        eprintln!(
            "harness CLEAN: {frames_applied} frames applied, reack=0, \
             base_sum_mismatch=0, sb2_rows={}, held={}, holes={}, \
             rows_not_received={rows_not_received}, held_drains={held_drains}, extent={:?}",
            st.sb2_rows,
            st.sb2_held.rows(),
            st.scrollback.view_len() - st.scrollback.len(),
            st.sb2_extent.map(|x| (x.avail_rows, x.evicted_upto)),
        );
    }

    #[test]
    fn dispatch_echo_set_swaps_predictor_and_banners() {
        let raw = pty_raw_mode();
        let mut st = test_state(3, 30);
        st.predict_model = PredictionModel::Never;
        st.initialized = true;

        let send = dispatch_palette_action(&mut st, &raw, "echo.set", &json!({ "model": "optimistic" }), 0);
        assert!(!send, "echo.set is client-local, no prompt send");
        assert_eq!(st.predict_model, PredictionModel::Optimistic);
        assert!(st.notify.message().contains("optimistic"), "banner names the new model");
        assert!(!st.initialized, "swapping the predictor forces a clean repaint");
    }

    #[test]
    fn dispatch_render_set_swaps_render_style_and_keeps_the_model() {
        // posh#192: the palette's `Render:` entries switch the prediction
        // render style in place through the same rebuild `echo.set` uses.
        let raw = pty_raw_mode();
        let mut st = test_state(3, 30);
        st.predict_model = PredictionModel::Optimistic;
        st.predict_render = RenderStyle::Lookalike;
        st.initialized = true;

        let send = dispatch_palette_action(&mut st, &raw, "render.set", &json!({ "style": "dim" }), 0);
        assert!(!send, "render.set is client-local, no prompt send");
        assert_eq!(st.predict_render, RenderStyle::Dim);
        assert_eq!(st.predict_model, PredictionModel::Optimistic, "model untouched");
        assert!(st.notify.message().contains("dim"), "banner names the style");
        assert!(!st.initialized, "swapping the renderer forces a clean repaint");

        // An unknown style is ignored, like an unknown echo model.
        dispatch_palette_action(&mut st, &raw, "render.set", &json!({ "style": "sparkly" }), 0);
        assert_eq!(st.predict_render, RenderStyle::Dim);

        // The palette offers one entry per style.
        let cmds = palette_commands(false, true, false, false, false, &no_stack());
        let styles: Vec<&str> = cmds
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c["action"]["method"] == "render.set")
            .filter_map(|c| c["action"]["params"]["style"].as_str())
            .collect();
        assert_eq!(styles, ["lookalike", "replace", "dim"]);
    }

    #[test]
    fn echo_set_pins_the_model_against_slow_link_escalation_and_adaptive_rearms() {
        // The palette's explicit choices and the FDR 0006 slow-link
        // auto-escalation share one rule: explicit pins, adaptive re-arms.
        let raw = pty_raw_mode();
        let mut st = test_state(3, 30);
        // Escalate by hand (the pure machine is pinned in predict::tests):
        // the header names it automatic; the stats dialog says so too.
        let mut esc = predict::EchoEscalation::new(true);
        assert_eq!(esc.tick(400.0, 0), None);
        assert_eq!(esc.tick(400.0, predict::ESCALATE_HOLD_MS), Some(PredictionModel::Optimistic));
        st.echo_escalation = esc;
        st.predict_model = PredictionModel::Optimistic;
        // The heading stays under posh-palette's ~42 content columns and
        // spells the model the way the Echo: labels do.
        let title = palette_title(412.4, PredictionModel::Optimistic, true);
        assert_eq!(title, "rtt 412ms · echo: optimistic (auto)");
        assert!(title.chars().count() <= 40, "{title}");
        assert_eq!(
            palette_title(12.0, PredictionModel::FromScratch, false),
            "rtt 12ms · echo: scratch"
        );
        assert!(predict_debug_summary(&st).contains("escalated (optimistic)"));

        // An explicit `Echo: always` pins: the machine stops governing.
        dispatch_palette_action(&mut st, &raw, "echo.set", &json!({ "model": "always" }), 0);
        assert_eq!(st.predict_model, PredictionModel::Always);
        assert!(!st.echo_escalation.governing());
        assert!(!st.echo_escalation.escalated());
        assert_eq!(palette_title(412.4, PredictionModel::Always, false), "rtt 412ms · echo: always");
        assert!(predict_debug_summary(&st).contains("off (model pinned"));

        // `Echo: adaptive` hands control back, un-escalated (re-evaluates
        // from the live SRTT) — iff the gate is on, which the default is.
        dispatch_palette_action(&mut st, &raw, "echo.set", &json!({ "model": "adaptive" }), 0);
        assert_eq!(st.predict_model, PredictionModel::Adaptive);
        assert_eq!(st.echo_escalation.governing(), predict::escalation_selected());
        assert!(!st.echo_escalation.escalated());

        // A sticky notice (the wedge banner) outranks the auto banner: the
        // model still swaps, the notice stays.
        st.notify.set_message(WEDGE_BANNER, true, 0);
        dispatch_palette_action(&mut st, &raw, "echo.set", &json!({ "model": "never" }), 0);
        assert_eq!(st.predict_model, PredictionModel::Never);
        assert_eq!(st.notify.message(), WEDGE_BANNER, "sticky banner not clobbered");

        // At startup the ENV pins too — `POSH_PREDICTION_MODEL=adaptive` is
        // an explicit choice even though it parses to the default variant;
        // only unset/empty (with the gate on) arms the machine.
        assert!(echo_escalation_governs(None, true));
        assert!(echo_escalation_governs(Some(""), true));
        assert!(!echo_escalation_governs(Some("adaptive"), true));
        assert!(!echo_escalation_governs(Some("optimistic"), true));
        assert!(!echo_escalation_governs(None, false), "gate off");
    }

    #[test]
    fn compose_skips_idle_ticks_but_not_time_driven_banners() {
        // github #35: idle ticks must not rebuild the full-grid snapshot —
        // but the skip may never eat time-driven output: the lateness
        // banner appears (and counts up) without any model change.
        let mut st = test_state(3, 30);
        assert!(
            !compose_frame(&mut st, 0).is_empty(),
            "first compose paints from scratch"
        );
        assert!(
            compose_frame(&mut st, 100).is_empty(),
            "idle tick composes nothing"
        );
        let late = compose_frame(&mut st, 10_000);
        assert!(
            String::from_utf8_lossy(&late).contains("Last contact"),
            "lateness banner must survive the idle fast path: {late:?}"
        );
        assert!(
            !compose_frame(&mut st, 11_000).is_empty(),
            "banner count-up keeps rendering"
        );
    }

    #[test]
    fn compose_renders_on_applied_frames() {
        let mut st = test_state(3, 20);
        let _ = compose_frame(&mut st, 0);
        let frame = ServerFrame {
            flags: 0,
            caps: vec![],
            frame_num: 1,
            input_ack: 0,
            echo_ack: 0,
            body: FrameBody::Full(b"hello".to_vec()),
        };
        assert!(apply_frame(&mut st, &frame));
        let bytes = compose_frame(&mut st, 10);
        assert!(
            String::from_utf8_lossy(&bytes).contains("hello"),
            "applied frame must compose: {bytes:?}"
        );
        assert!(
            compose_frame(&mut st, 20).is_empty(),
            "and the tick after it is idle again"
        );
    }

    /// FDR 0007 live debug banner: packs greedily to the width, draws bold
    /// reverse-video rows from row 0 (under the connection banner when one is
    /// up), rebuilds only on its refresh interval, and counts as a live
    /// overlay so the idle fast path keeps composing it.
    #[test]
    fn debug_banner_packs_draws_and_shifts_under_the_notice() {
        let segs: Vec<String> = ["aaaa", "bbbb", "cccccccc", "dd"].iter().map(|s| s.to_string()).collect();
        // 10 columns: "aaaa  bbbb" fills row 0, "cccccccc" row 1, "dd" is dropped.
        assert_eq!(pack_banner_rows(&segs, 10, 2), vec!["aaaa  bbbb", "cccccccc"]);
        assert_eq!(pack_banner_rows(&segs, 10, 1), vec!["aaaa  bbbb"]);

        let mut st = test_state(8, 60);
        st.debug_banner = true;
        st.initialized = true;
        st.last_render_state = (st.applied_num, st.server_term.generation());
        let bytes = compose_frame(&mut st, 1000);
        assert!(!bytes.is_empty(), "the banner is a live overlay, no fast-path skip");
        let row0: String = row_text(&st.last_drawn, 0);
        assert!(row0.starts_with("posh dbg rtt"), "{row0:?}");
        assert!(st.last_drawn.cell(0, 0).unwrap().style.inverse);
        assert_eq!(st.banner.next_at, 1000 + DEBUG_BANNER_REFRESH_MS);

        // Under a notice the banner starts on row 1.
        st.notify.set_message("hello", false, 1100);
        compose_frame(&mut st, 1100);
        assert!(row_text(&st.last_drawn, 0).starts_with("posh: hello"));
        assert!(row_text(&st.last_drawn, 1).starts_with("posh dbg"));

        // Turning it off restores the session content on the next compose.
        st.debug_banner = false;
        st.notify.set_message("", false, 1200);
        st.initialized = false;
        compose_frame(&mut st, 1200);
        assert!(!row_text(&st.last_drawn, 0).starts_with("posh dbg"));
    }

    /// A title set inside the session (OSC 0) rides the daemon's full dump,
    /// lands in the client model on apply, and is re-emitted to the OUTER
    /// terminal by the next compose — the whole client half of title
    /// propagation, on the same frame shape the relay and the mux bridge
    /// both forward.
    #[test]
    fn a_titled_full_frame_repaints_the_outer_title() {
        let mut st = test_state(5, 40);
        let mut term = Terminal::with_scrollback(5, 40, 0);
        term.process(b"\x1b]0;TITLE-TEST\x07hello");
        let dump = term.dump_vt();
        assert!(String::from_utf8_lossy(&dump).contains("\x1b]0;TITLE-TEST\x07"), "dump carries OSC 0");
        let frame = ServerFrame {
            flags: 0,
            caps: vec![],
            frame_num: 1,
            input_ack: 0,
            echo_ack: 0,
            body: FrameBody::Full(dump),
        };
        assert!(apply_frame(&mut st, &frame));
        assert_eq!(st.server_term.title(), "TITLE-TEST", "the client model holds the title");
        let bytes = compose_frame(&mut st, 0);
        assert!(
            String::from_utf8_lossy(&bytes).contains("\x1b]0;TITLE-TEST\x07"),
            "the paint re-emits the title to the outer terminal"
        );
        // A later frame with the same title emits nothing new for it.
        let bytes = compose_frame(&mut st, 50);
        assert!(!String::from_utf8_lossy(&bytes).contains("]0;"));
    }

    /// The default title: a session with no title of its own paints
    /// `host:session` on the first compose (so a switch replaces the previous
    /// session's title), and a title the session sets wins over it.
    #[test]
    fn untitled_session_paints_the_default_title_until_the_app_sets_one() {
        let _g = crate::picker::switch_test_guard();
        crate::picker::entered(&crate::picker::target_for(Some("box"), None, "dev"));
        let mut st = test_state(5, 40);
        let bytes = compose_frame(&mut st, 0);
        assert!(
            String::from_utf8_lossy(&bytes).contains("\x1b]0;box:dev\x07"),
            "first paint asserts the default"
        );
        let mut term = Terminal::with_scrollback(5, 40, 0);
        term.process(b"\x1b]0;MINE\x07");
        let frame = ServerFrame {
            flags: 0,
            caps: vec![],
            frame_num: 1,
            input_ack: 0,
            echo_ack: 0,
            body: FrameBody::Full(term.dump_vt()),
        };
        assert!(apply_frame(&mut st, &frame));
        let bytes = compose_frame(&mut st, 10);
        assert!(String::from_utf8_lossy(&bytes).contains("\x1b]0;MINE\x07"), "the app's title wins");

        // #193: an untitled session whose daemon reported its foreground
        // process on a frame titles itself `host:session · process`.
        let mut st = test_state(5, 40);
        let frame = ServerFrame {
            flags: 0,
            caps: vec![caps::encode_session_activity(&caps::SessionActivity {
                process: "clown".into(),
                title: String::new(),
            })],
            frame_num: 1,
            input_ack: 0,
            echo_ack: 0,
            body: FrameBody::Full(Terminal::with_scrollback(5, 40, 0).dump_vt()),
        };
        assert!(process_frame(&mut st, &frame));
        assert_eq!(st.session_activity.as_ref().map(|a| a.process.as_str()), Some("clown"));
        let bytes = compose_frame(&mut st, 20);
        assert!(
            String::from_utf8_lossy(&bytes).contains("\x1b]0;box:dev \u{b7} clown\x07"),
            "{:?}",
            String::from_utf8_lossy(&bytes)
        );
    }

    /// `CAP_SESSION_KIND` (id 20): the kind a frame carries is held on the
    /// client and mirrored onto the picker's current target, so the FDR 0016
    /// stack records what kind of session a switch leaves.
    #[test]
    fn session_kind_cap_is_held_and_feeds_the_current_target() {
        let _g = crate::picker::switch_test_guard();
        crate::picker::entered(&crate::picker::target_for(Some("box"), None, "dev"));
        assert_eq!(crate::picker::current_kind(), SessionKind::Unknown);
        let mut st = test_state(5, 40);
        assert_eq!(st.session_kind, SessionKind::Unknown);
        let frame = ServerFrame {
            flags: 0,
            caps: vec![caps::encode_session_kind(SessionKind::Anonymous)],
            frame_num: 1,
            input_ack: 0,
            echo_ack: 0,
            body: FrameBody::Full(Terminal::with_scrollback(5, 40, 0).dump_vt()),
        };
        assert!(process_frame(&mut st, &frame));
        assert_eq!(st.session_kind, SessionKind::Anonymous);
        assert_eq!(crate::picker::current_kind(), SessionKind::Anonymous);
    }

    /// RFC 0013 §5.2: the activity label a frame carries is mirrored onto the
    /// picker's current target like the kind, so a later pop notice (FDR
    /// 0020) can say what the session was doing.
    #[test]
    fn session_activity_cap_feeds_the_current_target() {
        let _g = crate::picker::switch_test_guard();
        crate::picker::entered(&crate::picker::target_for(Some("box"), None, "dev"));
        assert_eq!(crate::picker::current_activity(), "");
        let mut st = test_state(5, 40);
        let frame = ServerFrame {
            flags: 0,
            caps: vec![caps::encode_session_activity(&caps::SessionActivity {
                process: "nvim".into(),
                title: "notes.md".into(),
            })],
            frame_num: 1,
            input_ack: 0,
            echo_ack: 0,
            body: FrameBody::Full(Terminal::with_scrollback(5, 40, 0).dump_vt()),
        };
        assert!(process_frame(&mut st, &frame));
        assert_eq!(crate::picker::current_activity(), "notes.md \u{b7} nvim");
    }

    /// A paint destination that accepts everything, for the gauge tests.
    struct SwallowSink;

    impl TtySink for SwallowSink {
        fn write_budget(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            Ok(bytes.len())
        }
    }

    /// FDR 0006 time-to-paint: a keystroke the predictor paints closes a
    /// sample (with every phase filled) on the same iteration's render; one
    /// it does not paint counts as `unpainted`; a paste arms nothing. The
    /// gauge is on without POSH_DEBUG_LOG (`Stats::new` here is disabled).
    #[test]
    fn keystroke_to_paint_is_measured_per_iteration() {
        let mut st = test_state(6, 40);
        st.echo_on = true; // the safety gate is open
        let (p, r) = predict::build(PredictionModel::Always, RenderStyle::Replace, false);
        st.predict = p;
        st.renderer = r;
        st.predict_model = PredictionModel::Always;
        assert!(!st.stats.enabled(), "the gauge must not depend on the log");

        // A printable key: `always` predicts it, the compose paints it.
        assert!(process_user_input(&mut st, b"h", Instant::now()));
        assert!(st.paint_pending.is_some(), "the read armed a sample");
        render_to(&mut st, 0, &mut SwallowSink);
        assert!(st.paint_pending.is_none(), "the render consumed it");
        let paint = st.stats.paint_snapshot();
        assert_eq!(paint.count, 1, "one painted keystroke: {}", paint.format());
        assert_eq!(paint.unpainted, 0);
        assert!(paint.last.total_us >= paint.last.write_us);
        assert!(paint.last.compose_us > 0, "compose was timed for the sample");
        assert_eq!(paint.buckets.iter().sum::<u64>(), 1);

        // A paste (>100 bytes) resets the predictor and arms nothing.
        let paste = vec![b'x'; 101];
        assert!(process_user_input(&mut st, &paste, Instant::now()));
        assert!(st.paint_pending.is_none(), "a paste is not a predicted keystroke");
        render_to(&mut st, 1, &mut SwallowSink);
        assert_eq!(st.stats.paint_snapshot().count, 1);

        // `never` records nothing, so its keystroke is an unpainted one.
        let (p, r) = predict::build(PredictionModel::Never, RenderStyle::Replace, false);
        st.predict = p;
        st.renderer = r;
        st.initialized = false; // force a compose so the verdict is fresh
        assert!(process_user_input(&mut st, b"i", Instant::now()));
        render_to(&mut st, 2, &mut SwallowSink);
        let paint = st.stats.paint_snapshot();
        assert_eq!(paint.count, 1);
        assert_eq!(paint.unpainted, 1, "{}", paint.format());
    }

    /// posh#197 exploration: with `always` echo, predicted characters are
    /// reported appearing BEYOND the cursor before walking back. This drives the
    /// real `process_user_input` + `render_to` into a `Terminal` (the physical
    /// tty the user sees) and asserts the invariant the report says is violated:
    /// on the composed screen the cursor is never LEFT of the last painted
    /// glyph on its row (no character sits past the cursor). Covers plain
    /// end-of-line typing and a partial server confirm (the round-trip window).
    ///
    /// NOTE: this is an instrument. If it stays green, the model+compose path
    /// upholds the invariant and the live over-render is elsewhere (terminal
    /// write-ordering, or a server-frame sequence not modeled here) — a live
    /// capture is then the next step; do not read a green here as "no bug".
    #[test]
    fn always_echo_never_paints_a_glyph_beyond_the_cursor() {
        // Rightmost non-blank column on `row`, and the cursor column, as they
        // land on the physical tty after a compose.
        fn glyph_and_cursor(tty: &Terminal, row: u16) -> (Option<u16>, u16) {
            let snap = Snapshot::from_term(tty);
            let mut rightmost = None;
            for col in 0..snap.cols {
                if snap.cell(row, col).is_some_and(|c| !c.is_blank()) {
                    rightmost = Some(col);
                }
            }
            (rightmost, snap.cursor_col)
        }
        fn full_frame(num: u64, dump: Vec<u8>) -> ServerFrame {
            ServerFrame {
                flags: 0,
                caps: vec![],
                frame_num: num,
                input_ack: 0,
                echo_ack: 0,
                body: FrameBody::Full(dump),
            }
        }
        fn dump_of(rows: u16, cols: u16, bytes: &[u8]) -> Vec<u8> {
            let mut t = Terminal::with_scrollback(rows, cols, 0);
            t.process(bytes);
            t.dump_vt()
        }

        let (rows, cols) = (6u16, 40u16);
        let mut st = test_state(rows, cols);
        st.echo_on = true;
        let (p, r) = predict::build(PredictionModel::Always, RenderStyle::Replace, false);
        st.predict = p;
        st.renderer = r;
        st.predict_model = PredictionModel::Always;

        let mut sink = LossySink {
            tty: Terminal::with_scrollback(rows, cols, 0),
            frame: 0,
            drop_on: None,
        };

        // Prompt established by the server: "$ " with the cursor at column 2.
        assert!(apply_frame(&mut st, &full_frame(1, dump_of(rows, cols, b"$ "))));
        render_to(&mut st, 0, &mut sink);

        // Type "abc" ahead of any echo: `always` predicts each glyph and the
        // cursor immediately. The cursor must stay to the RIGHT of "abc".
        let mut fnum = 1u64;
        for b in b"abc" {
            assert!(process_user_input(&mut st, &[*b], Instant::now()));
            render_to(&mut st, fnum, &mut sink);
            fnum += 1;
            let (rightmost, cursor) = glyph_and_cursor(&sink.tty, 0);
            assert!(
                rightmost.is_none_or(|g| cursor > g),
                "typed ahead: glyph at col {rightmost:?} is not left of cursor col {cursor}",
            );
        }

        // Partial server confirm mid-round-trip: the server has echoed only
        // "a" (cursor at column 3), while "bc" are still local predictions.
        assert!(apply_frame(&mut st, &full_frame(2, dump_of(rows, cols, b"$ a"))));
        render_to(&mut st, fnum, &mut sink);
        let (rightmost, cursor) = glyph_and_cursor(&sink.tty, 0);
        assert!(
            rightmost.is_none_or(|g| cursor > g),
            "partial confirm: glyph at col {rightmost:?} is not left of cursor col {cursor}",
        );
    }

    /// posh#197, one layer down (the walk-back / erase path): when `always`
    /// predicts characters the server then does NOT echo — input consumed
    /// silently (a password prompt, a program that ate the keystrokes) — the
    /// optimistic glyphs must WALK BACK: `render_to`'s diff has to ERASE them
    /// from the physical tty, not leave them lingering beyond the cursor. This
    /// drives the real process_user_input -> process_frame (with acks past the
    /// predictions' expiry, forcing the cull) -> render_to, and asserts the tty
    /// has no glyph past the composed cursor after the walk-back. Same
    /// instrument caveat as the sibling test: a green here narrows #197 further
    /// (the diff erases correctly), it is not proof the live symptom is absent.
    #[test]
    fn always_echo_walk_back_erases_unechoed_predictions_from_the_tty() {
        fn dump_of(rows: u16, cols: u16, bytes: &[u8]) -> Vec<u8> {
            let mut t = Terminal::with_scrollback(rows, cols, 0);
            t.process(bytes);
            t.dump_vt()
        }
        let (rows, cols) = (6u16, 40u16);
        let mut st = test_state(rows, cols);
        st.echo_on = true;
        let (p, r) = predict::build(PredictionModel::Always, RenderStyle::Replace, false);
        st.predict = p;
        st.renderer = r;
        st.predict_model = PredictionModel::Always;
        let mut sink = LossySink {
            tty: Terminal::with_scrollback(rows, cols, 0),
            frame: 0,
            drop_on: None,
        };

        // Prompt, then type "abcd" ahead — `always` paints them optimistically.
        let full = |num: u64, d: Vec<u8>| ServerFrame {
            flags: 0,
            caps: vec![],
            frame_num: num,
            input_ack: 0,
            echo_ack: 0,
            body: FrameBody::Full(d),
        };
        assert!(apply_frame(&mut st, &full(1, dump_of(rows, cols, b"$ "))));
        render_to(&mut st, 0, &mut sink);
        for b in b"abcd" {
            assert!(process_user_input(&mut st, &[*b], Instant::now()));
        }
        render_to(&mut st, 1, &mut sink);
        assert_eq!(
            row_text(&Snapshot::from_term(&sink.tty), 0).trim_end(),
            "$ abcd",
            "the optimistic predictions are on the tty before the walk-back",
        );

        // The server consumed the input (input_ack/echo_ack past every
        // prediction's expiration frame, 1..=4) but the screen still shows just
        // "$ " — unechoed. The predictions expire and are culled, so the
        // composed line shrinks back to the prompt; the diff must erase "abcd".
        let mut settle = full(2, dump_of(rows, cols, b"$ "));
        settle.input_ack = 10;
        settle.echo_ack = 10;
        process_frame(&mut st, &settle);
        render_to(&mut st, 2, &mut sink);

        let snap = Snapshot::from_term(&sink.tty);
        let mut rightmost = None;
        for col in 0..snap.cols {
            if snap.cell(0, col).is_some_and(|c| !c.is_blank()) {
                rightmost = Some(col);
            }
        }
        assert!(
            rightmost.is_none_or(|g| snap.cursor_col > g),
            "walk-back left a glyph at col {rightmost:?} beyond cursor col {} (row: {:?})",
            snap.cursor_col,
            row_text(&snap, 0),
        );
    }

    /// A lossy in-memory paint destination for driving the real `render_to`.
    /// Feeds an outer `Terminal` (the physical tty the user sees), but DROPS the
    /// whole write on the frame index in `drop_on` — modeling write_all_retry
    /// spending its budget on a degraded link. The dropped frame reports 0 bytes
    /// written, exactly the short-write signal render_to reacts to.
    struct LossySink {
        tty: Terminal,
        frame: usize,
        drop_on: Option<usize>,
    }

    impl TtySink for LossySink {
        fn write_budget(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let dropped = self.drop_on == Some(self.frame);
            self.frame += 1;
            if dropped {
                Ok(0) // budget spent before any byte drained
            } else {
                self.tty.process(bytes);
                Ok(bytes.len())
            }
        }
    }

    // Regression guard for the "top line permanently unechoed" bug, driving the
    // REAL render_to through a lossy sink (#127 — no hand-mirrored copy).
    //
    // The renderer is DIFFERENTIAL: compose_frame diffs the model against
    // st.last_drawn (its belief about the physical tty) and emits only changed
    // cells, then commits `st.last_drawn = next` unconditionally. render_to
    // writes those bytes through the sink; a dropped write (budget spent on a
    // degraded link) leaves last_drawn ahead of the real screen, and — because
    // we only ever emit diffs — nothing would repaint those cells again. The
    // fix: on a short/failed write render_to forces a full repaint next tick
    // (initialized = false), resyncing the whole screen.
    //
    // Models the git-commit editor case: while the banner is up (link was late),
    // the app owns row 0; the paint that would clear the banner is DROPPED; the
    // user then types and the server echoes. Without the fix the stale banner
    // permanently corrupts the top line; with it, the forced repaint restores it.
    #[test]
    fn dropped_paint_resyncs_top_line_via_forced_repaint() {
        let (rows, cols) = (6u16, 40u16);
        let mut st = test_state(rows, cols);

        // The alt-screen editor: a commit buffer. Row 0 is the message first
        // line, where the cursor sits.
        let editor = |line1: &str| {
            let mut s = String::from("\x1b[?1049h\x1b[2J\x1b[H");
            s.push_str(line1); // row 0: the message first line
            s.push_str("\r\n\r\n# Please enter the commit message");
            s.push_str("\r\n# On branch master\r\n#\r\n# Changes:");
            // Park the cursor back on row 0, col after line1.
            s.push_str(&format!("\x1b[1;{}H", line1.chars().count() + 1));
            s.into_bytes()
        };

        let push_full = |st: &mut ClientState, num: u64, screen: Vec<u8>| {
            let frame = ServerFrame {
                flags: 0,
                caps: vec![],
                frame_num: num,
                input_ack: 0,
                echo_ack: 0,
                body: FrameBody::Full(screen),
            };
            assert!(apply_frame(st, &frame));
        };

        // Frame indices seen by the sink: 0 = initial paint, 1 = banner-appears,
        // 2 = banner-clear (DROPPED), 3.. = the typed "hello" echoes.
        let mut sink = LossySink {
            tty: Terminal::with_scrollback(rows, cols, 0),
            frame: 0,
            drop_on: Some(2),
        };

        // 1. Editor opens; fresh contact. Paint lands.
        push_full(&mut st, 1, editor(""));
        render_to(&mut st, 0, &mut sink);

        // 2. Link goes late (>6.5s): the banner appears on row 0. Paint lands.
        render_to(&mut st, 7000, &mut sink);
        assert!(
            row_text(&Snapshot::from_term(&sink.tty), 0).starts_with("posh:"),
            "banner should cover the tty row 0 while late"
        );

        // 3. Contact resumes: the banner-clear paint is DROPPED (the degraded→
        //    recovered transition where the write budget is spent). last_drawn
        //    advances anyway, so the tty is now stale — render_to must latch
        //    initialized = false for the next tick.
        st.notify.server_heard(9000);
        render_to(&mut st, 9000, &mut sink);
        assert!(
            !st.initialized,
            "render_to must force a repaint after a dropped write"
        );
        // Confirm the drop really did desync the tty (else the scenario is moot).
        assert!(
            row_text(&Snapshot::from_term(&sink.tty), 0).contains("Last contact"),
            "the dropped paint left the stale banner on the physical tty"
        );

        // 4. The user types "hello"; the server echoes each keystroke. The very
        //    next render_to composes with initialized = false, so it full-repaints
        //    and resyncs the whole screen onto the tty.
        for (i, prefix) in ["h", "he", "hel", "hell", "hello"].iter().enumerate() {
            push_full(&mut st, 2 + i as u64, editor(prefix));
            render_to(&mut st, 9100 + i as u64 * 10, &mut sink);
        }

        // With the fix, the physical tty converges on the model: every row
        // matches, with the top line showing exactly the typed text and no
        // banner residue.
        let tty_snap = Snapshot::from_term(&sink.tty);
        let model_snap = Snapshot::from_term(&st.server_term);
        for r in 0..rows as usize {
            assert_eq!(
                row_text(&tty_snap, r).trim_end(),
                row_text(&model_snap, r).trim_end(),
                "row {r} on the physical tty diverged from the model after recovery"
            );
        }
        assert_eq!(
            row_text(&tty_snap, 0).trim_end(),
            "hello",
            "the typed text echoed onto the physical top line after the repaint"
        );
    }

    /// The printable text of one snapshot row, spacer halves elided.
    fn row_text(s: &Snapshot, row: usize) -> String {
        s.cells[row]
            .iter()
            .filter(|c| c.width > 0)
            .map(|c| if c.ch == '\0' { ' ' } else { c.ch })
            .collect()
    }

    /// RFC 0002 §3: a `BODY_SCROLLBACK` advances the accumulated ring in row
    /// order without touching the visible model, and only when the client is
    /// at the body's base.
    #[test]
    fn scrollback_frames_accumulate_in_ring_order() {
        let mut st = test_state(3, 20);
        // A visible frame first so applied_num advances to a real base.
        let visible = ServerFrame {
            flags: 0,
            caps: vec![],
            frame_num: 1,
            input_ack: 0,
            echo_ack: 0,
            body: FrameBody::Full(b"prompt$ ".to_vec()),
        };
        assert!(apply_frame(&mut st, &visible));
        assert_eq!(st.applied_num, 1);
        assert!(st.scrollback.is_empty());

        // Two scrollback frames in sequence, each anchored to the prior.
        let sb1 = ServerFrame {
            frame_num: 2,
            body: FrameBody::Scrollback {
                base: 1,
                rows: vec![b"line one\r\n".to_vec(), b"line two\r\n".to_vec()],
            },
            ..visible.clone()
        };
        assert!(apply_frame(&mut st, &sb1));
        assert_eq!(st.applied_num, 2);
        assert_eq!(st.scrollback.len(), 2);
        let sb2 = ServerFrame {
            frame_num: 3,
            body: FrameBody::Scrollback {
                base: 2,
                rows: vec![b"line three\r\n".to_vec()],
            },
            ..visible.clone()
        };
        assert!(apply_frame(&mut st, &sb2));
        assert_eq!(st.applied_num, 3);
        assert_eq!(st.scrollback.len(), 3);
        assert_eq!(st.scrollback.row(0), Some(&b"line one\r\n"[..]));
        assert_eq!(st.scrollback.row(2), Some(&b"line three\r\n"[..]));

        // A body whose base does not match the client's state is not applied
        // (no double-append), and re-acks our newer state.
        let stale = ServerFrame {
            frame_num: 4,
            body: FrameBody::Scrollback {
                base: 2, // we are at 3
                rows: vec![b"dup\r\n".to_vec()],
            },
            ..visible.clone()
        };
        assert!(apply_frame(&mut st, &stale));
        assert_eq!(st.scrollback.len(), 3, "base mismatch must not append");
        assert_eq!(st.applied_num, 3);
    }

    /// RFC 0002 §1/§4: the client advertises `SCROLLBACK` in steady state,
    /// but ceases for exactly the post-resize message so the server restarts
    /// appended-row counting at the new width, then resumes.
    #[test]
    fn resize_ceases_scrollback_advertisement_for_one_message() {
        let mut st = test_state(5, 20);
        // Steady state: advertised every message.
        let caps = outgoing_caps(&mut st);
        assert!(caps::find(&caps, caps::CAP_SCROLLBACK).is_some());

        // Simulate the SIGWINCH bookkeeping: ring dropped, advertisement
        // suppressed once.
        st.scrollback.append(&[b"row\r\n".to_vec()]);
        st.scrollback.clear();
        st.suppress_scrollback_once = true;
        assert!(st.scrollback.is_empty());

        // The resize message must NOT advertise scrollback (still carries
        // the rest of the table).
        let caps = outgoing_caps(&mut st);
        assert!(
            caps::find(&caps, caps::CAP_SCROLLBACK).is_none(),
            "resize message must cease scrollback"
        );
        assert!(caps::find(&caps, caps::CAP_EXIT_STATUS).is_some());

        // And the very next message re-advertises to resume accumulation.
        let caps = outgoing_caps(&mut st);
        assert!(
            caps::find(&caps, caps::CAP_SCROLLBACK).is_some(),
            "scrollback resumes after the resize message"
        );
    }

    #[test]
    fn scrollback2_apply_rules_never_touch_applied_num() {
        // RFC 0009 §3/§4: dup discard, in-order append, forward-jump accept,
        // partial-overlap tail append, epoch gating — and applied_num is inert
        // throughout (the class-killing invariant).
        let mut st = test_state(5, 20);
        st.applied_num = 7;
        st.sb2_epoch = Some(3);
        let body = |epoch: u8, off: u64, n: usize| ServerFrame {
            flags: 0,
            caps: vec![],
            frame_num: 99,
            input_ack: 0,
            echo_ack: 0,
            body: FrameBody::Scrollback2 {
                epoch,
                row_offset: off,
                rows: (0..n).map(|i| format!("r{i}\r\n").into_bytes()).collect(),
            },
        };
        // Wrong epoch: a stale in-flight body from a superseded row space.
        assert!(apply_frame(&mut st, &body(2, 0, 2)));
        assert_eq!(st.sb2_rows, 0);
        assert!(st.scrollback.is_empty());
        // In-order append.
        assert!(apply_frame(&mut st, &body(3, 0, 2)));
        assert_eq!(st.sb2_rows, 2);
        assert_eq!(st.scrollback.len(), 2);
        // Fully-covered dup: discarded (idempotent under retransmit).
        assert!(apply_frame(&mut st, &body(3, 0, 2)));
        assert_eq!(st.sb2_rows, 2);
        assert_eq!(st.scrollback.len(), 2);
        // Partial overlap: only the rows past our count are appended (a
        // resend from a lagging ack, posh#225 Stage 3).
        assert!(apply_frame(&mut st, &body(3, 1, 3)));
        assert_eq!(st.sb2_rows, 4);
        assert_eq!(st.scrollback.len(), 4);
        // Forward jump (server-ring eviction): accepted; the gap is lost
        // history and the partial view is first-class (FDR 0005).
        assert!(apply_frame(&mut st, &body(3, 10, 1)));
        assert_eq!(st.sb2_rows, 11);
        assert_eq!(st.scrollback.len(), 5);
        // The invariant that kills the #95/#117 class:
        assert_eq!(st.applied_num, 7, "scrollback v2 must never advance applied_num");
    }

    /// posh#225 Stage 3: the session daemon resends from the viewport's
    /// cumulative ack, which can lag what the viewport already applied; the
    /// overlapping body's tail is appended exactly once.
    #[test]
    fn scrollback2_partial_overlap_appends_only_the_tail() {
        let mut st = test_state(5, 20);
        st.sb2_epoch = Some(1);
        let body = |off: u64, n: u64| ServerFrame {
            flags: 0,
            caps: vec![],
            frame_num: 1,
            input_ack: 0,
            echo_ack: 0,
            body: FrameBody::Scrollback2 {
                epoch: 1,
                row_offset: off,
                rows: (off..off + n).map(|i| format!("row {i:02}\r\n").into_bytes()).collect(),
            },
        };
        assert!(apply_frame(&mut st, &body(0, 10)));
        assert!(apply_frame(&mut st, &body(5, 10)));
        assert_eq!(st.sb2_rows, 15);
        assert_eq!(st.scrollback.len(), 15, "no duplicated rows");
        for i in 0..15 {
            let want = format!("row {i:02}\r\n").into_bytes();
            assert_eq!(st.scrollback.row(i), Some(&want[..]), "rows 0..15, each once, in order");
        }
    }

    #[test]
    fn scrollback2_epoch_adoption_resets_ring_and_count() {
        // RFC 0009 §1: the server's ack cap names the epoch; a change clears
        // the ring and zeroes the cumulative count; a repeat does not.
        let mut st = test_state(5, 20);
        st.scrollback.append(&[b"old\r\n".to_vec()]);
        st.sb2_rows = 5;
        st.sb2_epoch = Some(1);
        let frame = ServerFrame {
            flags: 0,
            caps: vec![caps::encode_scrollback2_ack(2)],
            frame_num: 1,
            input_ack: 0,
            echo_ack: 0,
            body: FrameBody::Empty,
        };
        process_frame(&mut st, &frame);
        assert_eq!(st.sb2_epoch, Some(2));
        assert_eq!(st.sb2_rows, 0);
        assert!(st.scrollback.is_empty(), "a fresh epoch clears the ring");
        st.sb2_rows = 4;
        st.scrollback.append(&[b"kept\r\n".to_vec()]);
        process_frame(&mut st, &frame);
        assert_eq!(st.sb2_rows, 4, "the same epoch again must not reset");
        assert_eq!(st.scrollback.len(), 1);
    }

    // ---- posh#225 Stage 4: the viewport tells eviction from loss (RFC 0009 §3.1) ----

    fn v2_rows(off: u64, n: u64) -> Vec<Vec<u8>> {
        (off..off + n).map(|i| format!("row {i:03}").into_bytes()).collect()
    }

    fn v2_frame(caps: Vec<caps::Cap>, body: FrameBody) -> ServerFrame {
        ServerFrame {
            flags: 0,
            caps,
            frame_num: 1,
            input_ack: 0,
            echo_ack: 0,
            body,
        }
    }

    fn v2_body_of(epoch: u8, off: u64, n: u64) -> FrameBody {
        FrameBody::Scrollback2 {
            epoch,
            row_offset: off,
            rows: v2_rows(off, n),
        }
    }

    /// A v2 body with no capability table (no epoch ack, no extent).
    fn v2_body(epoch: u8, off: u64, n: u64) -> ServerFrame {
        v2_frame(vec![], v2_body_of(epoch, off, n))
    }

    fn extent_caps(epoch: u8, avail_rows: u64, evicted_upto: u64) -> Vec<caps::Cap> {
        vec![
            caps::encode_scrollback2_ack(epoch),
            caps::encode_scrollback2_extent(&caps::Scrollback2Extent {
                epoch,
                avail_rows,
                evicted_upto,
            }),
        ]
    }

    /// An `Empty` frame carrying the id-10 epoch ack and the id-24 extent.
    fn extent_frame(epoch: u8, avail: u64, floor: u64) -> ServerFrame {
        v2_frame(extent_caps(epoch, avail, floor), FrameBody::Empty)
    }

    /// A v2 body carrying the epoch ack and the extent, as both senders send it.
    fn body_with_extent(epoch: u8, off: u64, n: u64, avail: u64, floor: u64) -> ServerFrame {
        v2_frame(extent_caps(epoch, avail, floor), v2_body_of(epoch, off, n))
    }

    /// A viewport holding v2 epoch 1 and nothing else.
    fn v2_state() -> ClientState {
        let mut st = test_state(5, 20);
        st.sb2_epoch = Some(1);
        st
    }

    /// The `acked_rows` the next outgoing message reports.
    fn acked(st: &mut ClientState) -> u64 {
        let caps = outgoing_caps(st);
        let entry = caps::find(&caps, caps::CAP_SCROLLBACK2).expect("v2 advertised");
        caps::decode_scrollback2_client(&entry.payload).unwrap().acked_rows
    }

    fn ring_rows(st: &ClientState) -> Vec<Vec<u8>> {
        (0..st.scrollback.len())
            .map(|i| st.scrollback.row(i).unwrap().to_vec())
            .collect()
    }

    /// The not-received holes in view order.
    fn holes(st: &ClientState) -> Vec<u64> {
        (0..st.scrollback.view_len())
            .filter_map(|i| match st.scrollback.view_row(i) {
                Some(sync::ViewRow::NotReceived(n)) => Some(n),
                _ => None,
            })
            .collect()
    }

    fn arriving(st: &ClientState) -> u64 {
        st.sb2_extent.expect("an extent").avail_rows - st.sb2_rows
    }

    /// The request is Init-persistent (RFC 0009 §5): the M2 bridge forms the
    /// daemon Init from the first message it sees, which may be the
    /// resize-suppressed one, so it rides every message, unlike id 10.
    #[test]
    fn outgoing_caps_requests_the_extent_with_scrollback2() {
        let mut st = test_state(5, 20);
        let request = caps::encode_scrollback2_extent_request();
        let c = outgoing_caps(&mut st);
        assert!(caps::find(&c, caps::CAP_SCROLLBACK2).is_some());
        assert_eq!(caps::find(&c, caps::CAP_SCROLLBACK2_EXTENT), Some(&request));
        st.suppress_scrollback_once = true;
        let c = outgoing_caps(&mut st);
        assert!(caps::find(&c, caps::CAP_SCROLLBACK2).is_none(), "id 10 ceases for the resize");
        assert_eq!(
            caps::find(&c, caps::CAP_SCROLLBACK2_EXTENT),
            Some(&request),
            "the extent request does not"
        );
    }

    #[test]
    fn without_an_extent_a_jump_is_accepted_and_labelled_not_received() {
        let mut st = v2_state();
        process_frame(&mut st, &v2_body(1, 0, 2));
        process_frame(&mut st, &v2_body(1, 10, 1));
        assert_eq!(st.sb2_rows, 11);
        assert_eq!(st.scrollback.len(), 3);
        assert_eq!(st.scrollback.view_row(2), Some(sync::ViewRow::NotReceived(8)));
        assert_eq!(st.scrollback.view_row(3), Some(sync::ViewRow::Row(b"row 010")));
        assert_eq!(acked(&mut st), 11);
    }

    #[test]
    fn a_jump_at_or_below_the_floor_is_not_received() {
        let mut st = v2_state();
        process_frame(&mut st, &v2_body(1, 0, 20));
        process_frame(&mut st, &body_with_extent(1, 30, 10, 40, 30));
        assert_eq!(holes(&st), vec![10]);
        assert_eq!(st.scrollback.len(), 30, "the 10 rows past the floor are appended");
        assert_eq!(st.scrollback.view_row(20), Some(sync::ViewRow::NotReceived(10)));
        assert_eq!(st.sb2_rows, 40);
        assert_eq!(acked(&mut st), 40);
    }

    /// Hold `30..40` past `T = 20` under an extent whose floor is 0.
    fn held_at_twenty() -> ClientState {
        let mut st = v2_state();
        process_frame(&mut st, &extent_frame(1, 40, 0));
        process_frame(&mut st, &v2_body(1, 0, 20));
        process_frame(&mut st, &v2_body(1, 30, 10));
        st
    }

    #[test]
    fn a_jump_above_the_floor_is_held_and_not_acked_past() {
        let mut st = held_at_twenty();
        assert_eq!(st.sb2_rows, 20);
        assert_eq!(st.scrollback.len(), 20);
        assert_eq!(holes(&st), Vec::<u64>::new());
        assert_eq!(st.sb2_held.rows(), 10);
        assert_eq!(acked(&mut st), 20, "the ack stays at the gap's start");
        assert_eq!(arriving(&st), 20, "the held gap is part of the arriving count");
    }

    #[test]
    fn the_resend_fills_the_gap_and_drains_what_was_held() {
        let mut st = held_at_twenty();
        process_frame(&mut st, &v2_body(1, 20, 10));
        assert_eq!(st.sb2_rows, 40);
        assert_eq!(ring_rows(&st), v2_rows(0, 40), "rows 0..40 in order");
        assert_eq!(holes(&st), Vec::<u64>::new());
        assert_eq!(st.sb2_held.rows(), 0);
        assert_eq!(acked(&mut st), 40);
    }

    #[test]
    fn a_floor_that_passes_a_held_gap_makes_it_not_received() {
        let mut st = held_at_twenty();
        process_frame(&mut st, &extent_frame(1, 40, 30));
        assert_eq!(holes(&st), vec![10]);
        assert_eq!(st.sb2_rows, 40);
        assert_eq!(st.sb2_held.rows(), 0);
        let mut want = v2_rows(0, 20);
        want.extend(v2_rows(30, 10));
        assert_eq!(ring_rows(&st), want, "the held rows appended after the hole");
        assert_eq!(st.scrollback.view_row(20), Some(sync::ViewRow::NotReceived(10)));
    }

    #[test]
    fn the_floor_alone_settles_a_gap_with_nothing_held() {
        let mut st = v2_state();
        process_frame(&mut st, &extent_frame(1, 20, 0));
        process_frame(&mut st, &v2_body(1, 0, 20));
        process_frame(&mut st, &extent_frame(1, 60, 35));
        assert_eq!(holes(&st), vec![15]);
        assert_eq!(st.sb2_rows, 35);
        assert_eq!(arriving(&st), 25);
        assert_eq!(acked(&mut st), 35, "rows that can never arrive are acked past");
    }

    #[test]
    fn an_extent_of_another_epoch_is_ignored_and_a_new_epoch_clears_it() {
        let mut st = v2_state();
        process_frame(&mut st, &v2_body(1, 0, 10));
        process_frame(&mut st, &v2_body(1, 15, 5));
        assert_eq!(holes(&st), vec![5], "a no-extent jump, labelled");
        process_frame(&mut st, &extent_frame(1, 40, 0));
        process_frame(&mut st, &v2_body(1, 30, 10));
        assert_eq!((st.sb2_rows, st.sb2_held.rows()), (20, 10));
        let x = st.sb2_extent;
        let other = caps::encode_scrollback2_extent(&caps::Scrollback2Extent {
            epoch: 2,
            avail_rows: 90,
            evicted_upto: 60,
        });
        process_frame(&mut st, &v2_frame(vec![other], FrameBody::Empty));
        assert_eq!(st.sb2_extent, x, "an extent of another epoch is ignored");
        assert_eq!((st.sb2_rows, st.sb2_held.rows()), (20, 10));
        assert_eq!(holes(&st), vec![5]);

        process_frame(&mut st, &v2_frame(vec![caps::encode_scrollback2_ack(2)], FrameBody::Empty));
        assert_eq!(st.sb2_epoch, Some(2));
        assert_eq!(st.sb2_extent, None);
        assert_eq!(st.sb2_held.rows(), 0);
        assert_eq!(st.scrollback.view_len(), 0, "the ring and its holes are cleared");
        assert_eq!(st.sb2_rows, 0);
    }

    #[test]
    fn the_extent_only_moves_forward() {
        let mut st = v2_state();
        process_frame(&mut st, &extent_frame(1, 50, 30));
        process_frame(&mut st, &extent_frame(1, 40, 10));
        let x = st.sb2_extent.unwrap();
        assert_eq!((x.avail_rows, x.evicted_upto), (50, 30), "a reordered older extent");
        process_frame(&mut st, &extent_frame(1, 45, 35));
        let x = st.sb2_extent.unwrap();
        assert_eq!((x.avail_rows, x.evicted_upto), (50, 35), "each field its own maximum");
    }

    #[test]
    fn an_own_resize_clears_the_extent_and_what_was_held() {
        let mut st = held_at_twenty();
        process_frame(&mut st, &v2_body(1, 50, 1)); // nothing marks this either
        reset_history_for_own_resize(&mut st);
        assert_eq!(st.sb2_extent, None);
        assert_eq!(st.sb2_held.rows(), 0);
        assert_eq!((st.sb2_epoch, st.sb2_rows), (None, 0));
        assert_eq!(st.scrollback.view_len(), 0);
        assert!(st.suppress_scrollback_once);
    }

    #[test]
    fn held_bodies_past_the_bound_are_discarded_for_the_resend() {
        let mut st = v2_state();
        process_frame(&mut st, &extent_frame(1, 5_000, 0));
        let per = crate::remote::history::SB2_ROWS_PER_BODY;
        // Four full bodies past a 10-row gap fill the buffer exactly.
        for k in 0..4 {
            process_frame(&mut st, &v2_body(1, 10 + k * per, per));
        }
        assert_eq!(st.sb2_held.rows(), sync::SB2_HELD_MAX_ROWS);
        let past = 10 + 4 * per;
        process_frame(&mut st, &v2_body(1, past, per));
        assert_eq!(st.sb2_held.rows(), sync::SB2_HELD_MAX_ROWS, "the fifth is discarded");
        assert_eq!(st.sb2_rows, 0);
        // The resend fills the gap; the held four drain; the fifth is owed.
        process_frame(&mut st, &v2_body(1, 0, 10));
        assert_eq!(st.sb2_rows, past);
        assert_eq!(st.sb2_held.rows(), 0);
        assert_eq!(acked(&mut st), past, "the go-back-N resend starts at the discarded body");
        process_frame(&mut st, &v2_body(1, past, per));
        assert_eq!(st.sb2_rows, past + per);
        assert_eq!(ring_rows(&st), v2_rows(0, past + per));
        assert_eq!(holes(&st), Vec::<u64>::new());
    }

    /// The resend timeout of the end-to-end cursor tests.
    const CURSOR_RTO: u64 = 100;

    /// A 5x20 session terminal with a `ring`-row scrollback, its screen
    /// filled so every further line scrolls one row, and a fresh cursor
    /// (unbounded window, as in `server_loop`) opened at its total.
    fn session_and_cursor(ring: usize) -> (Terminal, crate::remote::history::HistoryCursor) {
        use crate::remote::history::{HistoryCursor, HistoryStart};
        let mut term = Terminal::with_scrollback(5, 20, ring);
        term.process(b"a\r\nb\r\nc\r\nd\r\n");
        let mut cursor = HistoryCursor::new((5, 20));
        cursor.activate(HistoryStart::Fresh, term.primary_scrollback_total());
        (term, cursor)
    }

    /// Scroll `n` distinct rows into the session terminal's ring.
    fn scroll_session(term: &mut Terminal, n: u64) {
        let first = term.primary_scrollback_total();
        for i in first..first + n {
            term.process(format!("{i:04}\r\n").as_bytes());
        }
    }

    /// The cursor's next body as `server_loop` frames it: id 10 (the epoch)
    /// and the extent beside it.
    fn cursor_frame(cursor: &mut crate::remote::history::HistoryCursor, term: &Terminal, now: u64) -> ServerFrame {
        let (epoch, body) = cursor.next_body(term, now, CURSOR_RTO, u64::MAX);
        let mut table = vec![caps::encode_scrollback2_ack(epoch)];
        table.extend(cursor.extent(term).as_ref().map(caps::encode_scrollback2_extent));
        v2_frame(table, body)
    }

    /// The real sender (`HistoryCursor`, unbounded window as in
    /// `server_loop`) and this viewport over a link that drops the first
    /// body: frames carry id 10 and the cursor's extent, as `server_loop`
    /// builds them. Returns the viewport and the session terminal.
    fn repair_after_losing_the_first_body(ring: usize, scrolled: u64) -> (ClientState, Terminal) {
        use crate::remote::history::HistoryCursor;
        const RTO: u64 = CURSOR_RTO;
        let (mut term, mut cursor) = session_and_cursor(ring);
        scroll_session(&mut term, scrolled);
        let send = cursor_frame;
        let mut st = test_state(5, 20);
        let mut frames = Vec::new();
        while cursor.wants(term.primary_scrollback_total(), 0, RTO, u64::MAX) {
            frames.push(send(&mut cursor, &term, 0));
        }
        assert!(!frames.is_empty());
        for frame in &frames[1..] {
            process_frame(&mut st, frame);
        }
        let total = term.primary_scrollback_total();
        let ack = |st: &mut ClientState, cursor: &mut HistoryCursor, now: u64| {
            if let Some(epoch) = st.sb2_epoch {
                cursor.on_ack(epoch, acked(st), now, total);
            }
        };
        ack(&mut st, &mut cursor, 0);
        assert!(cursor.wants(term.primary_scrollback_total(), RTO, RTO, u64::MAX), "a resend is due");
        process_frame(&mut st, &send(&mut cursor, &term, RTO));
        ack(&mut st, &mut cursor, RTO);
        (st, term)
    }

    fn session_rows(term: &Terminal) -> Vec<Vec<u8>> {
        (0..term.primary_scrollback_len())
            .map(|i| term.dump_scrollback_row(i).unwrap())
            .collect()
    }

    #[test]
    fn a_cursor_and_a_viewport_repair_a_lost_body_without_a_hole() {
        let (st, term) = repair_after_losing_the_first_body(1000, 600);
        assert_eq!(st.sb2_rows, 600);
        assert_eq!(st.sb2_held.rows(), 0);
        assert_eq!(ring_rows(&st), session_rows(&term), "the 600 rows in order");
        assert_eq!(holes(&st), Vec::<u64>::new(), "a lost body is not a hole");

        let (st, term) = repair_after_losing_the_first_body(50, 200);
        assert_eq!(st.sb2_rows, 200);
        assert_eq!(holes(&st), vec![150], "eviction is exactly one hole");
        assert_eq!(st.scrollback.view_row(0), Some(sync::ViewRow::NotReceived(150)));
        assert_eq!(ring_rows(&st), session_rows(&term), "the 50 retained rows");

        // Hold and eviction at once: the floor is 600, so the bodies start
        // there (600..856, 856..900); the first is lost, the second held
        // above the settled floor until the resend fills 600..856.
        let (st, term) = repair_after_losing_the_first_body(300, 900);
        assert_eq!(st.sb2_rows, 900);
        assert_eq!(st.sb2_held.rows(), 0);
        assert_eq!(holes(&st), vec![600], "eviction is exactly one hole, loss none");
        assert_eq!(st.scrollback.view_row(0), Some(sync::ViewRow::NotReceived(600)));
        assert_eq!(ring_rows(&st), session_rows(&term), "the 300 retained rows in order");
    }

    /// The viewport resized A→B→A and the message carrying B was lost, so
    /// the sender never bumped: the viewport re-adopts the same epoch at
    /// `T = 0` while the sender's ack stands at 20. Every body lands past
    /// `T` and above the floor — held — and the ack of 0 cannot move the
    /// sender's backwards, so without the reset rule the resend from 20
    /// would be held again until the ring evicted past 20. The sender reads
    /// the 0 as a reset and answers with a fresh epoch.
    #[test]
    fn a_viewport_reset_under_the_same_epoch_gets_a_fresh_epoch_not_a_held_stall() {
        let (mut term, mut cursor) = session_and_cursor(1000);
        let mut st = test_state(5, 20);
        scroll_session(&mut term, 20);
        process_frame(&mut st, &cursor_frame(&mut cursor, &term, 0));
        assert_eq!((st.sb2_epoch, st.sb2_rows), (Some(1), 20));
        assert!(cursor.on_ack(1, acked(&mut st), 0, term.primary_scrollback_total()));

        // The SIGWINCH path; the cursor hears of no size change.
        reset_history_for_own_resize(&mut st);
        let resize_msg = outgoing_caps(&mut st);
        assert!(caps::find(&resize_msg, caps::CAP_SCROLLBACK2).is_none(), "suppressed for the resize");

        scroll_session(&mut term, 5);
        process_frame(&mut st, &cursor_frame(&mut cursor, &term, 10));
        assert_eq!((st.sb2_epoch, st.sb2_rows), (Some(1), 0), "the same epoch, re-adopted at 0");
        assert_eq!(st.sb2_held.rows(), 5, "the body at 20 is held: the stall's signature");
        assert_eq!(acked(&mut st), 0);
        let total = term.primary_scrollback_total();
        assert!(!cursor.on_ack(1, acked(&mut st), 10, total), "a reset, not an advance");
        assert_eq!(cursor.epoch(), Some(2), "the reset bumps at once");

        process_frame(&mut st, &cursor_frame(&mut cursor, &term, 10));
        assert_eq!(st.sb2_epoch, Some(2), "a fresh epoch, adopted");
        assert_eq!(st.sb2_rows, 0);
        assert_eq!(st.sb2_held.rows(), 0, "what was held belonged to the old row space");
        assert_eq!(st.scrollback.view_len(), 0, "the ring is cleared");

        for (now, n) in [(20, 3), (30, 4)] {
            scroll_session(&mut term, n);
            process_frame(&mut st, &cursor_frame(&mut cursor, &term, now));
            let before = cursor.acked_rows();
            assert!(
                cursor.on_ack(2, acked(&mut st), now, term.primary_scrollback_total()),
                "the ack advances again"
            );
            assert_eq!(cursor.acked_rows(), before + n);
        }
        assert_eq!(st.sb2_rows, 7);
        assert_eq!(st.sb2_held.rows(), 0);
        assert_eq!(holes(&st), Vec::<u64>::new());
        assert_eq!(ring_rows(&st), session_rows(&term)[term.primary_scrollback_len() - 7..].to_vec());
    }

    /// posh#225 Stage 2: with the gate on (`test_state`'s `paced: true`; the
    /// env default is pinned by `paced_gate_is_on_unless_switched_off`) a
    /// viewport advertises CAP_PACED on every message (the bridge forms the
    /// daemon Init from whichever arrives first).
    #[test]
    fn outgoing_caps_advertises_paced_when_the_gate_is_on() {
        let mut st = test_state(5, 20);
        let caps = outgoing_caps(&mut st);
        let entry = caps::find(&caps, caps::CAP_PACED).expect("paced advertised");
        assert_eq!(caps::decode_paced(&entry.payload), Some(caps::PACED_VERSION));
    }

    /// `POSH_PACED=0`: today's delivery, nothing advertised.
    #[test]
    fn outgoing_caps_omits_paced_when_the_gate_is_off() {
        let mut st = test_state(5, 20);
        st.paced = false;
        assert!(caps::find(&outgoing_caps(&mut st), caps::CAP_PACED).is_none());
    }

    #[test]
    fn outgoing_caps_advertises_v2_and_drops_v1_once_acked() {
        // RFC 0009 §1: v2 always advertised (it carries the per-message ack);
        // the v1 entry rides only until the server acknowledges v2.
        let mut st = test_state(5, 20);
        let caps = outgoing_caps(&mut st);
        assert!(caps::find(&caps, caps::CAP_SCROLLBACK2).is_some());
        assert!(caps::find(&caps, caps::CAP_SCROLLBACK).is_some());

        st.sb2_epoch = Some(4);
        st.sb2_rows = 123;
        let caps = outgoing_caps(&mut st);
        assert!(
            caps::find(&caps, caps::CAP_SCROLLBACK).is_none(),
            "v1 dropped once v2 is acked"
        );
        let entry = caps::find(&caps, caps::CAP_SCROLLBACK2).expect("v2 advertised");
        let c = caps::decode_scrollback2_client(&entry.payload).unwrap();
        assert_eq!((c.epoch, c.acked_rows), (4, 123));
    }

    /// RFC 0002 §3: a `Full` visible reset re-establishes the visible screen
    /// but MUST NOT clear the durable accumulated scrollback ring.
    #[test]
    fn full_body_preserves_accumulated_scrollback() {
        let mut st = test_state(3, 20);
        let base = ServerFrame {
            flags: 0,
            caps: vec![],
            frame_num: 1,
            input_ack: 0,
            echo_ack: 0,
            body: FrameBody::Full(b"a".to_vec()),
        };
        assert!(apply_frame(&mut st, &base));
        let sb = ServerFrame {
            frame_num: 2,
            body: FrameBody::Scrollback {
                base: 1,
                rows: vec![b"kept\r\n".to_vec()],
            },
            ..base.clone()
        };
        assert!(apply_frame(&mut st, &sb));
        assert_eq!(st.scrollback.len(), 1);

        // A later Full (e.g. after loss) resets the visible model only.
        let full = ServerFrame {
            frame_num: 3,
            body: FrameBody::Full(b"recovered".to_vec()),
            ..base
        };
        assert!(apply_frame(&mut st, &full));
        assert_eq!(st.scrollback.len(), 1, "Full must not clear the ring");
        assert_eq!(st.scrollback.row(0), Some(&b"kept\r\n"[..]));
    }

    // --- scrollback scroll-view (FDR 0005) -----------------------------------
    // (the pure `MouseFilter` scroll-tick test moved to `remote::scrollview`;
    // the tests below exercise the offset/compose wiring against `ClientState`.)

    #[test]
    fn scroll_offset_clamps_to_ring_and_returns_to_live_at_bottom() {
        let mut st = test_state(5, 20);
        for _ in 0..2 {
            st.scrollback.append(&[b"x\r\n".to_vec()]); // ring depth 2
        }
        scroll_by(&mut st, 1); // +WHEEL_STEP lines, clamped to the ring depth
        assert_eq!(st.scroll_offset, 2);
        scroll_by(&mut st, -1); // back down past the bottom → live view
        assert_eq!(st.scroll_offset, 0);
    }

    #[test]
    fn append_while_scrolled_bumps_offset_to_freeze_viewport() {
        let mut st = test_state(3, 20);
        for i in 0..5 {
            st.scrollback.append(&[format!("r{i}\r\n").into_bytes()]);
        }
        st.applied_num = 1;
        set_scroll(&mut st, 5); // scrolled to the top of history
        // Two more rows scroll off while we are scrolled up.
        let sb = ServerFrame {
            flags: 0,
            caps: vec![],
            frame_num: 2,
            input_ack: 0,
            echo_ack: 0,
            body: FrameBody::Scrollback {
                base: 1,
                rows: vec![b"r5\r\n".to_vec(), b"r6\r\n".to_vec()],
            },
        };
        assert!(apply_frame(&mut st, &sb));
        assert_eq!(st.scrollback.len(), 7);
        assert_eq!(
            st.scroll_offset, 7,
            "offset bumped by the appended rows so the viewport stays anchored"
        );
    }

    #[test]
    fn scroll_frame_renders_history_window_with_indicator() {
        let mut st = test_state(5, 20);
        for s in ["line0", "line1", "line2", "line3"] {
            st.scrollback.append(&[format!("{s}\r\n").into_bytes()]);
        }
        set_scroll(&mut st, 4); // scroll to the top of history
        let bytes = compose_scroll_frame(&mut st);
        assert!(!bytes.is_empty(), "scroll frame must render");

        // Replay onto a fresh terminal of the same size and read it back.
        let mut v = Terminal::with_scrollback(5, 20, 0);
        v.process(&bytes);
        let snap = Snapshot::from_term(&v);
        let row = |r: u16| -> String {
            (0..20)
                .filter_map(|c| snap.cell(r, c))
                .map(|cell| if cell.ch == '\0' { ' ' } else { cell.ch })
                .collect::<String>()
                .trim_end()
                .to_string()
        };
        assert!(row(0).contains("SCROLLBACK"), "indicator on the top row: {:?}", row(0));
        assert!(row(1).contains("line1"), "history rendered below the bar: {:?}", row(1));
    }

    #[test]
    fn scroll_frame_is_memoized_until_state_changes() {
        let mut st = test_state(5, 20);
        for _ in 0..4 {
            st.scrollback.append(&[b"h\r\n".to_vec()]);
        }
        set_scroll(&mut st, 3);
        assert!(!compose_scroll_frame(&mut st).is_empty(), "first scroll frame paints");
        assert!(
            compose_scroll_frame(&mut st).is_empty(),
            "unchanged scroll state re-renders nothing"
        );
        set_scroll(&mut st, 2); // offset changed → repaint
        assert!(!compose_scroll_frame(&mut st).is_empty());
    }

    // ---- posh#225 Task 4.3: the scroll view anchors across holes and arrivals ----

    /// A 6x100 viewport holding v2 epoch 1, and the tty it draws onto (wide
    /// enough for the whole scroll bar).
    fn v2_scroll_state() -> (ClientState, Terminal) {
        let mut st = test_state(6, 100);
        st.sb2_epoch = Some(1);
        (st, Terminal::with_scrollback(6, 100, 0))
    }

    /// Draw the scroll view onto `tty`; its rows, trimmed both ends.
    fn scroll_view(st: &mut ClientState, tty: &mut Terminal) -> Vec<String> {
        tty.process(&compose_scroll_frame(st));
        let snap = Snapshot::from_term(tty);
        (0..snap.cells.len())
            .map(|r| row_text(&snap, r).trim().to_string())
            .collect()
    }

    /// Scroll so the first history row under the bar (tty row 1) is view
    /// row 5 — `row 005` while nothing below it is a hole.
    fn scroll_to_view_row_five(st: &mut ClientState) {
        let total = history_view_len(st) + st.rows as usize;
        set_scroll(st, total - st.rows as usize - 4);
    }

    fn history_view_len(st: &ClientState) -> usize {
        scrollview::history_view_len(&st.scrollback, history_arriving(st))
    }

    /// A v2 body of CRLF-terminated `row NNN` rows, as a server ships them
    /// (`v2_body`'s bare rows would run together on screen).
    fn drawn_body(off: u64, n: u64) -> ServerFrame {
        let rows = (off..off + n).map(|i| format!("row {i:03}\r\n").into_bytes()).collect();
        v2_frame(
            vec![],
            FrameBody::Scrollback2 {
                epoch: 1,
                row_offset: off,
                rows,
            },
        )
    }

    #[test]
    fn filling_a_held_gap_while_scrolled_up_keeps_the_text_being_read_still() {
        let (mut st, mut tty) = v2_scroll_state();
        process_frame(&mut st, &extent_frame(1, 40, 0));
        process_frame(&mut st, &drawn_body(0, 20));
        process_frame(&mut st, &drawn_body(30, 10)); // held past the gap
        assert_eq!(history_arriving(&st), 20);
        scroll_to_view_row_five(&mut st);
        assert_eq!(scroll_view(&mut st, &mut tty)[1], "row 005");

        process_frame(&mut st, &drawn_body(20, 10));
        assert_eq!(st.scrollback.len(), 40, "the ring gained the gap and what was held");
        assert_eq!(history_arriving(&st), 0, "the arriving row vanishes");
        let view = scroll_view(&mut st, &mut tty);
        assert_eq!(view[1], "row 005", "{view:?}");
        assert!(view.iter().all(|r| !r.contains("···")), "{view:?}");
    }

    #[test]
    fn a_hole_appearing_while_scrolled_up_keeps_the_text_still() {
        let (mut st, mut tty) = v2_scroll_state();
        process_frame(&mut st, &extent_frame(1, 40, 0));
        process_frame(&mut st, &drawn_body(0, 20));
        scroll_to_view_row_five(&mut st);
        assert_eq!(scroll_view(&mut st, &mut tty)[1], "row 005");

        process_frame(&mut st, &extent_frame(1, 40, 30)); // the floor passes T
        assert_eq!(holes(&st), vec![10]);
        assert_eq!(scroll_view(&mut st, &mut tty)[1], "row 005");
    }

    #[test]
    fn the_arriving_count_falling_repaints_without_moving_the_view() {
        let (mut st, mut tty) = v2_scroll_state();
        process_frame(&mut st, &extent_frame(1, 40, 0));
        process_frame(&mut st, &drawn_body(0, 20));
        scroll_to_view_row_five(&mut st);
        let view = scroll_view(&mut st, &mut tty);
        assert_eq!(view[1], "row 005");
        assert!(view[0].contains("· 20 lines still arriving"), "{view:?}");

        process_frame(&mut st, &drawn_body(20, 5));
        assert_eq!(history_arriving(&st), 15);
        let view = scroll_view(&mut st, &mut tty);
        assert_eq!(view[1], "row 005", "{view:?}");
        assert!(view[0].contains("· 15 lines still arriving"), "{view:?}");
    }

    #[test]
    fn the_wheel_reaches_the_oldest_row_past_holes_and_the_arriving_row() {
        let (mut st, mut tty) = v2_scroll_state();
        process_frame(&mut st, &extent_frame(1, 60, 10)); // rows 0..10: a hole
        process_frame(&mut st, &drawn_body(10, 10));
        process_frame(&mut st, &extent_frame(1, 60, 30)); // rows 20..30: a hole
        assert_eq!(holes(&st), vec![10, 10]);
        assert_eq!(history_arriving(&st), 30);
        scroll_by(&mut st, 100);
        assert_eq!(st.scroll_offset, history_view_len(&st), "the top of the view");
        // View row 0 (the oldest hole) sits under the bar.
        assert_eq!(scroll_view(&mut st, &mut tty)[1], "row 010", "the oldest ring row");
    }

    #[test]
    fn deccolm_frame_does_not_resize_local_model_past_tty_width() {
        let mut st = test_state(24, 80);
        let (rows, cols) = (24u16, 80u16);

        // Server dump replaying 132-column mode (DECSET 40 allows DECCOLM,
        // DECSET 3 switches): the local model must stay at the tty size or
        // every subsequent render paints a 132-col image onto 80 cols.
        let frame = ServerFrame {
            flags: 0,
            caps: vec![],
            frame_num: 1,
            input_ack: 0,
            echo_ack: 0,
            body: FrameBody::Full(b"\x1b[?40h\x1b[?3h132-col mode".to_vec()),
        };
        assert!(apply_frame(&mut st, &frame));
        assert_eq!(st.server_term.rows(), rows);
        assert_eq!(
            st.server_term.cols(),
            cols,
            "DECCOLM resized the client model away from the tty width"
        );
    }
}
