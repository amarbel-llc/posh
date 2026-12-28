//! `posh agent status` (posh#273): one line, run on the REMOTE host, that
//! says whether the forwarded agent works now and, if not, why — as far as
//! this host can see — with the time it last served a request.
//!
//! The answer is assembled from what the host holds: the `agent/sock` link,
//! one bounded agent request through it, the target endpoint's status
//! socket (RFC 0013 §4, which carries the client's agent-service state of
//! RFC 0011 §5.1), the endpoint's persisted state record (which outlives
//! the endpoint, so a failure after it exited still names a cause), the
//! other endpoints' status sockets, and `SSH_AUTH_SOCK` when it is not
//! posh's path. [`verdict`] is pure over that [`Observation`]; the I/O that
//! fills it is [`observe`].

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::remote::caps::AgentService;
use crate::util;

/// The window inside which a peer counts as present: the endpoint's own
/// fast-fail threshold, so the command and the endpoint agree.
const PEER_PRESENT_MS: u64 = crate::remote::agent::AGENT_PEER_ACTIVE;

/// The bound on the one agent request the command makes.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Wall-clock seconds since the epoch (the record's clock; `now_ms` is
/// monotonic and means nothing outside this process).
pub fn unix_now_s() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

// ---------------------------------------------------------------------------
// The persisted state record: `agent/<stem>.state`, one line, rewritten
// atomically by a mux-named endpoint on every change that matters and left
// behind when it exits.

/// How a mux-named endpoint's life ended, as its record says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointEnd {
    /// Still running when the record was written.
    Running,
    /// The client went silent for the peer timeout.
    PeerSilent,
    /// A terminating signal.
    Signal,
}

impl EndpointEnd {
    fn token(self) -> &'static str {
        match self {
            EndpointEnd::Running => "running",
            EndpointEnd::PeerSilent => "peer-silent",
            EndpointEnd::Signal => "signal",
        }
    }

    fn from_token(s: &str) -> Option<EndpointEnd> {
        [EndpointEnd::Running, EndpointEnd::PeerSilent, EndpointEnd::Signal]
            .into_iter()
            .find(|e| e.token() == s)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateRecord {
    /// Unix seconds this record was written.
    pub written: u64,
    /// What the client last said about its agent service; `None` = it never
    /// said (a client older than RFC 0011 §5.1).
    pub client: Option<AgentService>,
    pub peer_active: bool,
    /// Unix seconds an agent reply last came back from the client.
    pub last_served: Option<u64>,
    pub end: EndpointEnd,
}

const RECORD_MAGIC: &str = "posh-agent-state v1";

impl StateRecord {
    pub fn encode(&self) -> String {
        format!(
            "{RECORD_MAGIC} written={} client={} peer={} last_served={} end={}\n",
            self.written,
            self.client.map_or("unknown", AgentService::token),
            if self.peer_active { "active" } else { "silent" },
            self.last_served
                .map_or_else(|| "never".to_string(), |t| t.to_string()),
            self.end.token(),
        )
    }

    /// `None` for anything that is not a v1 record; unknown keys are skipped
    /// so a later version may append.
    pub fn parse(text: &str) -> Option<StateRecord> {
        let rest = text.lines().next()?.strip_prefix(RECORD_MAGIC)?;
        let mut rec = StateRecord {
            written: 0,
            client: None,
            peer_active: false,
            last_served: None,
            end: EndpointEnd::Running,
        };
        let mut saw_written = false;
        for kv in rest.split_whitespace() {
            let (k, v) = kv.split_once('=')?;
            match k {
                "written" => {
                    rec.written = v.parse().ok()?;
                    saw_written = true;
                }
                "client" => rec.client = AgentService::from_token(v),
                "peer" => rec.peer_active = v == "active",
                "last_served" => rec.last_served = v.parse().ok(),
                "end" => rec.end = EndpointEnd::from_token(v)?,
                _ => {}
            }
        }
        saw_written.then_some(rec)
    }
}

/// `agent/<stem>.state` beside the endpoint's socket.
pub fn record_path(agent_dir: &Path, stem: &str) -> PathBuf {
    agent_dir.join(format!("{stem}.state"))
}

/// Best-effort atomic rewrite (temp + rename): a diagnostic must never stall
/// or fail the endpoint.
pub fn write_record(path: &Path, rec: &StateRecord) {
    let tmp = path.with_extension("state.tmp");
    if std::fs::write(&tmp, rec.encode()).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

pub fn read_record(path: &Path) -> Option<StateRecord> {
    StateRecord::parse(&std::fs::read_to_string(path).ok()?)
}

/// The endpoint loop's record keeper: writes on a change of the client's
/// service state or the peer's presence, on a newly served request (at most
/// every [`SERVED_WRITE_MIN_S`] seconds), and once at the end.
pub struct RecordKeeper {
    path: Option<PathBuf>,
    rec: StateRecord,
    last_write: u64,
}

const SERVED_WRITE_MIN_S: u64 = 5;

impl RecordKeeper {
    /// `path` is `None` for an srv-named endpoint (no record kept).
    pub fn new(path: Option<PathBuf>) -> RecordKeeper {
        let rec = StateRecord {
            written: unix_now_s(),
            client: None,
            peer_active: false,
            last_served: None,
            end: EndpointEnd::Running,
        };
        let mut k = RecordKeeper {
            path,
            rec,
            last_write: 0,
        };
        k.flush();
        k
    }

    pub fn client(&self) -> Option<AgentService> {
        self.rec.client
    }

    pub fn last_served(&self) -> Option<u64> {
        self.rec.last_served
    }

    pub fn set_client(&mut self, s: AgentService) {
        if self.rec.client != Some(s) {
            self.rec.client = Some(s);
            self.flush();
        }
    }

    pub fn set_peer_active(&mut self, active: bool) {
        if self.rec.peer_active != active {
            self.rec.peer_active = active;
            self.flush();
        }
    }

    pub fn served(&mut self) {
        let now = unix_now_s();
        self.rec.last_served = Some(now);
        if now.saturating_sub(self.last_write) >= SERVED_WRITE_MIN_S {
            self.flush();
        }
    }

    pub fn end(&mut self, end: EndpointEnd) {
        self.rec.end = end;
        self.flush();
    }

    fn flush(&mut self) {
        if let Some(p) = &self.path {
            self.rec.written = unix_now_s();
            self.last_write = self.rec.written;
            write_record(p, &self.rec);
        }
    }
}

// ---------------------------------------------------------------------------
// The observation and the verdict.

/// Where `agent/sock` leads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Link {
    /// No `agent/sock` at all.
    Missing,
    /// `agent/sock` names `target`; `stem` is its endpoint name when it is a
    /// posh endpoint's socket (`mux-<client>` or `srv-<pid>`).
    To { target: PathBuf, stem: Option<String> },
}

/// The outcome of one bounded agent request (list identities).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    /// An identities answer with this many keys.
    Keys(usize),
    /// Connected, but the request was refused: a failure answer, or the
    /// socket closed without one.
    Refused,
    /// Nothing listens: ECONNREFUSED or no socket file.
    NoListener,
    /// Connected, no answer within the bound.
    Timeout,
    /// Anything else, as text.
    Error(String),
}

impl Probe {
    fn label(&self) -> String {
        match self {
            Probe::Keys(n) => format!("{n} key(s)"),
            Probe::Refused => "request refused".to_string(),
            Probe::NoListener => "nothing listens (connection refused)".to_string(),
            Probe::Timeout => format!("no answer in {}s", PROBE_TIMEOUT.as_secs()),
            Probe::Error(e) => e.clone(),
        }
    }
}

/// What the target endpoint's status socket said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Live {
    pub heard_ms: u64,
    pub client: Option<AgentService>,
    pub last_served: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    pub now: u64,
    pub link: Link,
    pub probe: Probe,
    /// The link target's status line, when it answers.
    pub live: Option<Live>,
    /// The link target's state record, when it has one.
    pub record: Option<StateRecord>,
    /// Another endpoint on this host whose client is present and serving.
    pub sibling_serving: Option<String>,
    /// `SSH_AUTH_SOCK` and its probe, when it is not posh's `agent/sock`.
    pub front: Option<(PathBuf, Probe)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Working { keys: usize },
    /// D: posh's agent works, what `SSH_AUTH_SOCK` points at does not.
    FrontFails { front: PathBuf, probe: Probe },
    /// A: the client serves the agent only while a posh session to this
    /// host is open on it, and none is. `ended`: its endpoint has exited.
    NoSession { ended: bool },
    /// The client's endpoint forwards no agent at all.
    ClientForwardsNoAgent,
    /// B: `agent/sock` is held by an endpoint that cannot serve, while
    /// another one could.
    SiblingHolds { holder: String, serving: String },
    /// C: the client went silent while serving. `ended`: the endpoint gave
    /// up and exited.
    LinkLost { ended: bool },
    /// No posh endpoint here, and no record of one.
    NoEndpoint,
    /// None of the above fits; the text says what was seen.
    Unexplained(String),
}

impl Verdict {
    pub fn ok(&self) -> bool {
        matches!(self, Verdict::Working { .. })
    }
}

fn client_of(link: &Link) -> Option<&str> {
    match link {
        Link::To { stem: Some(s), .. } => s.strip_prefix("mux-"),
        _ => None,
    }
}

/// The pure verdict over what the host can see.
pub fn verdict(obs: &Observation) -> Verdict {
    if obs.link == Link::Missing {
        return Verdict::NoEndpoint;
    }
    if let Probe::Keys(keys) = obs.probe {
        return match &obs.front {
            Some((front, p)) if !matches!(p, Probe::Keys(_)) => Verdict::FrontFails {
                front: front.clone(),
                probe: p.clone(),
            },
            _ => Verdict::Working { keys },
        };
    }
    let holder = match &obs.link {
        Link::To { stem: Some(s), .. } => s.clone(),
        Link::To { target, .. } => target.display().to_string(),
        Link::Missing => unreachable!("handled above"),
    };
    if let Some(serving) = &obs.sibling_serving {
        if *serving != holder {
            return Verdict::SiblingHolds {
                holder,
                serving: serving.clone(),
            };
        }
    }
    match (&obs.live, &obs.record) {
        // The endpoint is up and answers its status socket.
        (Some(live), _) => {
            if live.heard_ms >= PEER_PRESENT_MS {
                return Verdict::LinkLost { ended: false };
            }
            match live.client {
                Some(AgentService::NoSession) => Verdict::NoSession { ended: false },
                Some(AgentService::NoAgent) => Verdict::ClientForwardsNoAgent,
                Some(AgentService::Serving) => Verdict::Unexplained(format!(
                    "the client is present and says it serves, but the request failed ({}): \
                     check the agent on the client",
                    obs.probe.label()
                )),
                None => Verdict::Unexplained(format!(
                    "the client is present but did not say whether it serves (an older posh \
                     client); request: {}",
                    obs.probe.label()
                )),
            }
        }
        // The endpoint is gone; its record says how it was when it went.
        (None, Some(rec)) if rec.end != EndpointEnd::Running || obs.probe == Probe::NoListener => {
            match rec.client {
                Some(AgentService::NoSession) => Verdict::NoSession { ended: true },
                Some(AgentService::NoAgent) => Verdict::ClientForwardsNoAgent,
                _ if rec.end == EndpointEnd::Signal => Verdict::Unexplained(
                    "the endpoint was stopped by a signal".to_string(),
                ),
                _ => Verdict::LinkLost { ended: true },
            }
        }
        (None, _) if obs.probe == Probe::NoListener => Verdict::NoEndpoint,
        _ => Verdict::Unexplained(format!(
            "agent/sock -> {holder}: {}; no status from it",
            obs.probe.label()
        )),
    }
}

/// `2026-12-28T00:35:41Z` from unix seconds (civil-from-days, UTC).
pub fn utc_label(t: u64) -> String {
    let days = (t / 86_400) as i64;
    let secs = t % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        secs / 3600,
        (secs / 60) % 60,
        secs % 60
    )
}

/// The one line `posh agent status` prints.
pub fn render(obs: &Observation, v: &Verdict) -> String {
    let client = client_of(&obs.link).unwrap_or("the client");
    let head = match v {
        Verdict::Working { keys } => format!("ok: the forwarded agent works ({keys} key(s), from {client})"),
        Verdict::FrontFails { front, probe } => format!(
            "FAIL: posh's agent works, but SSH_AUTH_SOCK ({}) does not ({}): the fault is in \
             what SSH_AUTH_SOCK points at, not posh",
            front.display(),
            probe.label()
        ),
        Verdict::NoSession { ended } => format!(
            "FAIL: {client} serves its agent here only while a posh session to this host is open \
             on it, or a keep lasts, and neither is{}; to serve it with no window open, run \
             `posh agent keep` for this host on {client} (FDR 0014)",
            if *ended { "; its endpoint has exited" } else { "" }
        ),
        Verdict::ClientForwardsNoAgent => {
            format!("FAIL: {client}'s posh endpoint forwards no agent (forwarding off, or no agent there)")
        }
        Verdict::SiblingHolds { holder, serving } => format!(
            "FAIL: agent/sock is held by {holder}, which cannot serve, while {serving} could \
             (posh#196)"
        ),
        Verdict::LinkLost { ended } => format!(
            "FAIL: the link to {client} was lost while it was serving{}",
            if *ended {
                "; the endpoint gave up and exited (it comes back on the next connect)"
            } else {
                "; the endpoint is waiting for it"
            }
        ),
        Verdict::NoEndpoint => "FAIL: no posh agent endpoint on this host (no posh client has forwarded an agent here, or its record is gone)".to_string(),
        Verdict::Unexplained(text) => format!("FAIL: {text}"),
    };
    let served = obs
        .live
        .as_ref()
        .and_then(|l| l.last_served)
        .or_else(|| obs.record.as_ref().and_then(|r| r.last_served));
    let since = match (&obs.live, &obs.record) {
        (None, Some(r)) if !v.ok() => format!("; endpoint record of {}", utc_label(r.written)),
        _ => String::new(),
    };
    match served {
        Some(t) => format!(
            "{head}; last served {} ({}s ago){since}",
            utc_label(t),
            obs.now.saturating_sub(t)
        ),
        None => format!("{head}; never served{since}"),
    }
}

// ---------------------------------------------------------------------------
// The I/O that fills an Observation.

/// One `SSH2_AGENTC_REQUEST_IDENTITIES` (11), bounded; reads the answer's
/// type and key count (12 = `SSH2_AGENT_IDENTITIES_ANSWER`).
pub fn probe_agent(path: &Path) -> Probe {
    let mut s = match UnixStream::connect(path) {
        Ok(s) => s,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
            ) =>
        {
            return Probe::NoListener
        }
        Err(e) => return Probe::Error(format!("connect: {e}")),
    };
    let _ = s.set_read_timeout(Some(PROBE_TIMEOUT));
    let _ = s.set_write_timeout(Some(PROBE_TIMEOUT));
    if s.write_all(&[0, 0, 0, 1, 11]).is_err() {
        return Probe::Refused;
    }
    let mut head = [0u8; 5];
    match s.read_exact(&mut head) {
        Ok(()) => {}
        Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
            return Probe::Timeout
        }
        Err(_) => return Probe::Refused,
    }
    if head[4] != 12 {
        return Probe::Refused;
    }
    let mut n = [0u8; 4];
    match s.read_exact(&mut n) {
        Ok(()) => Probe::Keys(u32::from_be_bytes(n) as usize),
        Err(_) => Probe::Refused,
    }
}

/// One status line from `<stem>.status.sock` (connect, read to EOF).
fn read_status_line(path: &Path) -> Option<String> {
    let mut s = UnixStream::connect(path).ok()?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
    let mut out = String::new();
    s.read_to_string(&mut out).ok()?;
    (!out.is_empty()).then_some(out)
}

fn field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.split_whitespace()
        .find_map(|kv| kv.strip_prefix(key)?.strip_prefix('='))
}

/// The status-line facts the verdict reads (RFC 0013 §4 line, plus the
/// RFC 0011 §5.1 `client_agent=` and `last_served=` fields).
pub fn parse_live(line: &str) -> Option<Live> {
    let heard_ms = field(line, "heard")?.strip_suffix("ms")?.parse().ok()?;
    Some(Live {
        heard_ms,
        client: field(line, "client_agent").and_then(AgentService::from_token),
        last_served: field(line, "last_served").and_then(|v| v.parse().ok()),
    })
}

fn stem_of_target(target: &Path) -> Option<String> {
    let name = target.file_name()?.to_str()?;
    let stem = name.strip_suffix(".sock")?;
    (stem.starts_with("mux-") || stem.starts_with("srv-")).then(|| stem.to_string())
}

/// Fills an [`Observation`] from the agent directory under `base`.
pub fn observe(base: &Path, auth_sock: Option<&Path>) -> Observation {
    let dir = base.join("agent");
    let well_known = crate::remote::agent::well_known_sock(base);
    let link = match std::fs::read_link(&well_known) {
        Ok(t) => {
            let target = if t.is_absolute() { t } else { dir.join(t) };
            let stem = stem_of_target(&target);
            Link::To { target, stem }
        }
        // A plain socket at agent/sock (not a link) is still a door.
        Err(_) if well_known.exists() => Link::To {
            target: well_known.clone(),
            stem: None,
        },
        Err(_) => Link::Missing,
    };
    let probe = if link == Link::Missing {
        Probe::NoListener
    } else {
        probe_agent(&well_known)
    };
    let stem = match &link {
        Link::To { stem: Some(s), .. } => Some(s.clone()),
        _ => None,
    };
    let live = stem
        .as_ref()
        .and_then(|s| read_status_line(&dir.join(format!("{s}.status.sock"))))
        .and_then(|l| parse_live(&l));
    let record = stem.as_ref().and_then(|s| read_record(&record_path(&dir, s)));
    let sibling_serving = std::fs::read_dir(&dir).ok().and_then(|entries| {
        entries.flatten().find_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let s = name.strip_suffix(".status.sock")?;
            if Some(s) == stem.as_deref() {
                return None;
            }
            let l = parse_live(&read_status_line(&e.path())?)?;
            (l.heard_ms < PEER_PRESENT_MS && l.client == Some(AgentService::Serving))
                .then(|| s.to_string())
        })
    });
    let front = auth_sock
        .filter(|p| !same_socket(p, &well_known))
        .map(|p| (p.to_path_buf(), probe_agent(p)));
    Observation {
        now: unix_now_s(),
        link,
        probe,
        live,
        record,
        sibling_serving,
        front,
    }
}

/// Whether two paths lead to the same socket (one may be a link to the
/// other); a path that cannot be resolved compares by its spelling.
fn same_socket(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

/// `posh agent status`: prints the line; exit status 0 only when it works.
pub fn cmd_status() -> util::Result<bool> {
    let auth = std::env::var_os("SSH_AUTH_SOCK").map(PathBuf::from);
    let obs = observe(&crate::session::socket_base_from_env(), auth.as_deref());
    let v = verdict(&obs);
    println!("posh agent: {}", render(&obs, &v));
    Ok(v.ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mux_link() -> Link {
        Link::To {
            target: PathBuf::from("/run/posh/agent/mux-laptop.sock"),
            stem: Some("mux-laptop".to_string()),
        }
    }

    fn obs(link: Link, probe: Probe) -> Observation {
        Observation {
            now: 1_000_000,
            link,
            probe,
            live: None,
            record: None,
            sibling_serving: None,
            front: None,
        }
    }

    fn live(heard_ms: u64, client: Option<AgentService>) -> Option<Live> {
        Some(Live {
            heard_ms,
            client,
            last_served: Some(999_000),
        })
    }

    fn record(client: Option<AgentService>, end: EndpointEnd) -> Option<StateRecord> {
        Some(StateRecord {
            written: 999_500,
            client,
            peer_active: false,
            last_served: Some(999_000),
            end,
        })
    }

    #[test]
    fn verdict_working() {
        let o = Observation {
            live: live(200, Some(AgentService::Serving)),
            ..obs(mux_link(), Probe::Keys(5))
        };
        assert_eq!(verdict(&o), Verdict::Working { keys: 5 });
        let line = render(&o, &verdict(&o));
        assert!(line.starts_with("ok: "), "{line}");
        assert!(line.contains("laptop"), "{line}");
    }

    #[test]
    fn verdict_no_session_while_the_endpoint_lingers() {
        // A, live: the client is present but holds no session ref.
        let o = Observation {
            live: live(200, Some(AgentService::NoSession)),
            ..obs(mux_link(), Probe::Refused)
        };
        assert_eq!(verdict(&o), Verdict::NoSession { ended: false });
        let line = render(&o, &verdict(&o));
        assert!(line.contains("only while a posh session"), "{line}");
        assert!(line.contains("posh agent keep"), "the verdict names the remedy: {line}");
        assert!(line.contains("last served"), "{line}");
    }

    #[test]
    fn verdict_no_session_after_the_endpoint_exited() {
        // A, the operator's case: the endpoint exited after the client's
        // linger; agent/sock still names its socket, nothing listens, and
        // the record says the client had stopped serving.
        let o = Observation {
            record: record(Some(AgentService::NoSession), EndpointEnd::PeerSilent),
            ..obs(mux_link(), Probe::NoListener)
        };
        assert_eq!(verdict(&o), Verdict::NoSession { ended: true });
        let line = render(&o, &verdict(&o));
        assert!(line.contains("has exited"), "{line}");
        assert!(line.contains("endpoint record of"), "{line}");
    }

    #[test]
    fn verdict_sibling_that_cannot_serve_holds_the_socket() {
        // B: the link names an endpoint whose client is gone while another
        // endpoint's client is present and serving.
        let o = Observation {
            live: live(40_000, Some(AgentService::Serving)),
            sibling_serving: Some("mux-desk".to_string()),
            ..obs(mux_link(), Probe::Refused)
        };
        assert_eq!(
            verdict(&o),
            Verdict::SiblingHolds {
                holder: "mux-laptop".to_string(),
                serving: "mux-desk".to_string()
            }
        );
    }

    #[test]
    fn verdict_link_lost() {
        // C, endpoint still waiting: the client was serving, then silence.
        let o = Observation {
            live: live(30_000, Some(AgentService::Serving)),
            ..obs(mux_link(), Probe::Refused)
        };
        assert_eq!(verdict(&o), Verdict::LinkLost { ended: false });
        // C, endpoint gone: it exited on silence while the client served.
        let o = Observation {
            record: record(Some(AgentService::Serving), EndpointEnd::PeerSilent),
            ..obs(mux_link(), Probe::NoListener)
        };
        assert_eq!(verdict(&o), Verdict::LinkLost { ended: true });
    }

    #[test]
    fn verdict_no_endpoint_at_all() {
        assert_eq!(verdict(&obs(Link::Missing, Probe::NoListener)), Verdict::NoEndpoint);
        // A dead socket with no record (an older posh's leftover).
        assert_eq!(verdict(&obs(mux_link(), Probe::NoListener)), Verdict::NoEndpoint);
    }

    #[test]
    fn verdict_front_fails_while_posh_works() {
        // D: posh's agent/sock answers, SSH_AUTH_SOCK does not.
        let o = Observation {
            front: Some((PathBuf::from("/home/u/front.sock"), Probe::Timeout)),
            ..obs(mux_link(), Probe::Keys(5))
        };
        assert!(matches!(verdict(&o), Verdict::FrontFails { .. }));
        assert!(render(&o, &verdict(&o)).contains("not posh"));
    }

    #[test]
    fn verdict_client_forwards_no_agent() {
        let o = Observation {
            live: live(100, Some(AgentService::NoAgent)),
            ..obs(mux_link(), Probe::Refused)
        };
        assert_eq!(verdict(&o), Verdict::ClientForwardsNoAgent);
    }

    #[test]
    fn state_record_round_trips_and_tolerates_appended_keys() {
        let r = record(Some(AgentService::NoSession), EndpointEnd::PeerSilent).unwrap();
        assert_eq!(StateRecord::parse(&r.encode()), Some(r.clone()));
        let longer = r.encode().trim_end().to_string() + " future=1\n";
        assert_eq!(StateRecord::parse(&longer), Some(r));
        assert_eq!(StateRecord::parse("something else"), None);
        let never = StateRecord {
            client: None,
            last_served: None,
            ..record(None, EndpointEnd::Running).unwrap()
        };
        assert_eq!(StateRecord::parse(&never.encode()), Some(never));
    }

    #[test]
    fn live_parses_the_status_line() {
        let line = "posh 0.4.4+abc pid=7 peer=127.0.0.1:1 heard=1234ms agent_channels=0 \
                    opened_total=3 owns_agent_sock=true session_channels=0 \
                    client_agent=off-no-session last_served=999000 forward=off\n";
        assert_eq!(
            parse_live(line),
            Some(Live {
                heard_ms: 1234,
                client: Some(AgentService::NoSession),
                last_served: Some(999_000)
            })
        );
        // An older endpoint's line: no client field, still parses.
        let old = "posh 0.4.3 pid=7 peer=none heard=5ms agent_channels=0\n";
        assert_eq!(parse_live(old).unwrap().client, None);
    }

    #[test]
    fn utc_label_formats_known_instants() {
        assert_eq!(utc_label(0), "1970-01-01T00:00:00Z");
        // A known instant: 2026-12-28T00:35:41Z.
        assert_eq!(utc_label(1_798_418_141), "2026-12-28T00:35:41Z");
        assert_eq!(utc_label(951_782_400), "2000-02-29T00:00:00Z");
    }
}
