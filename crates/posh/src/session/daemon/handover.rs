//! posh#276 PROTOTYPE: hand a running session daemon to a new build.
//!
//! Nothing a user can start reaches this module. Production passes no
//! [`Sender`] to the daemon loop, so the control socket below is never bound;
//! only tests (and the trial recipe, which runs those tests' binary) bind it.
//! FDR 0017 Phase 2 describes the idea; the RFC that follows from this
//! prototype is the contract. The prototype settles one open choice,
//! the parentage of the shell, by building both ways:
//!
//! * **A, exec**: the old process turns itself into the new build
//!   (`COMMIT_EXEC`). It stays the shell's parent. After the exec there is no
//!   way back.
//! * **B, caretaker**: the old process passes the descriptors on (`COMMIT_FDS`,
//!   SCM_RIGHTS) and stays as a tiny caretaker that waits for the shell and
//!   reports its status. Until the new process says `TAKEN` there is a way
//!   back.
//!
//! The sequence on the control socket (`<session>.handover`, one successor at
//! a time):
//!
//! 1. `HELLO`/`HELLO_ACK`: protocol number and build id.
//! 2. `SNAPSHOT_REQ`/`SNAPSHOT`: the onlooker step. The new build asks for the
//!    screen as `dump_vt()` plus its text, replays it into its own terminal
//!    and checks that its copy is equal. Nothing changes in the old daemon.
//! 3. `COMMIT_FDS` or `COMMIT_EXEC`: the old daemon stops reading the PTY (the
//!    unread output waits in the kernel and goes with the master), takes a
//!    final snapshot and sends it with the descriptors and a manifest of its
//!    clients, then waits for `TAKEN` (B) or execs (A).
//!
//! Before `TAKEN` (B) or the exec (A) any failure leaves the old daemon
//! serving, with nothing lost.

#![cfg_attr(not(test), allow(dead_code))]

use std::io::{self, Read};
use std::mem::ManuallyDrop;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::time::Duration;

use posh_proto::caps::SessionKind;
use posh_term::Terminal;

use super::{queue_replay, ClientConn, Daemon, Reaper, SCROLLBACK};
use crate::pty::PtyChild;
use crate::remote::caps;
use crate::session::ipc;
use crate::session::Config;
use crate::util;

/// The control protocol's number. A different number is refused.
pub(super) const PROTO: u8 = 1;
/// The most descriptors one message carries: master, listener, status
/// listener and the clients. More clients than this refuses the commit.
const MAX_FDS: usize = 200;
const MAX_MSG: usize = 64 * 1024 * 1024;
/// How long either side waits for the other inside one step.
const STEP_TIMEOUT: Duration = Duration::from_secs(5);

// macOS gap (posh#214): `MSG_NOSIGNAL` and `MSG_CMSG_CLOEXEC` do not exist
// there (it would use `SO_NOSIGPIPE` and `fcntl(FD_CLOEXEC)` on each received
// descriptor), and there is no `memfd_create` (it would use an unlinked
// temporary file), so way A refuses. The prototype is test-only; this keeps
// the crate compiling.
#[cfg(target_os = "linux")]
const SEND_FLAGS: libc::c_int = libc::MSG_NOSIGNAL;
#[cfg(not(target_os = "linux"))]
const SEND_FLAGS: libc::c_int = 0;
#[cfg(target_os = "linux")]
const RECV_FLAGS: libc::c_int = libc::MSG_CMSG_CLOEXEC;
#[cfg(not(target_os = "linux"))]
const RECV_FLAGS: libc::c_int = 0;

/// An anonymous in-memory file for the state, or -1.
fn memfd() -> RawFd {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: memfd_create with a static name; the result is checked by
        // the caller.
        unsafe { libc::memfd_create(c"posh-handover".as_ptr(), 0) }
    }
    #[cfg(not(target_os = "linux"))]
    {
        -1
    }
}

/// Message kinds on the control socket.
pub(super) mod msg {
    pub const HELLO: u8 = 1;
    pub const HELLO_ACK: u8 = 2;
    pub const REFUSE: u8 = 3;
    pub const SNAPSHOT_REQ: u8 = 4;
    pub const SNAPSHOT: u8 = 5;
    pub const ABORT: u8 = 7;
    pub const COMMIT_FDS: u8 = 8;
    pub const STATE: u8 = 9;
    pub const TAKEN: u8 = 10;
    pub const COMMIT_EXEC: u8 = 11;
    pub const EXECING: u8 = 12;
    pub const EXITED: u8 = 13;
}

// ---------------------------------------------------------------------------
// Wire pieces

#[derive(Default)]
struct W(Vec<u8>);

impl W {
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn bytes(&mut self, b: &[u8]) {
        self.u32(b.len() as u32);
        self.0.extend_from_slice(b);
    }
    fn str(&mut self, s: &str) {
        self.bytes(s.as_bytes());
    }
}

struct R<'a>(&'a [u8]);

fn short() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "handover message too short")
}

impl<'a> R<'a> {
    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        if self.0.len() < n {
            return Err(short());
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> io::Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn bytes(&mut self) -> io::Result<&'a [u8]> {
        let n = self.u32()? as usize;
        self.take(n)
    }
    fn string(&mut self) -> io::Result<String> {
        String::from_utf8(self.bytes()?.to_vec())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "handover string not utf-8"))
    }
}

/// One message with the descriptors that rode with it.
pub(super) struct Msg {
    pub kind: u8,
    pub payload: Vec<u8>,
    pub fds: Vec<RawFd>,
}

/// Sends `kind` + `payload`, with `fds` attached (SCM_RIGHTS) to the first
/// bytes. The socket is blocking with a send timeout.
pub(super) fn send_msg(fd: RawFd, kind: u8, payload: &[u8], fds: &[RawFd]) -> io::Result<()> {
    if fds.len() > MAX_FDS {
        return Err(io::Error::other("too many descriptors for one message"));
    }
    let mut data = Vec::with_capacity(5 + payload.len());
    data.push(kind);
    data.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    data.extend_from_slice(payload);
    let mut iov = libc::iovec {
        iov_base: data.as_ptr() as *mut libc::c_void,
        iov_len: data.len(),
    };
    // SAFETY: the msghdr points at `iov`, `cbuf` and the fd array, all of
    // which outlive the sendmsg call; CMSG_* only compute offsets in `cbuf`.
    let sent = unsafe {
        let space = libc::CMSG_SPACE((fds.len() * 4) as u32) as usize;
        let mut cbuf = vec![0u8; if fds.is_empty() { 0 } else { space }];
        let mut hdr: libc::msghdr = std::mem::zeroed();
        hdr.msg_iov = &mut iov;
        hdr.msg_iovlen = 1;
        if !fds.is_empty() {
            hdr.msg_control = cbuf.as_mut_ptr() as *mut libc::c_void;
            hdr.msg_controllen = space as _;
            let c = libc::CMSG_FIRSTHDR(&hdr);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN((fds.len() * 4) as u32) as _;
            std::ptr::copy_nonoverlapping(
                fds.as_ptr() as *const u8,
                libc::CMSG_DATA(c),
                fds.len() * 4,
            );
        }
        libc::sendmsg(fd, &hdr, SEND_FLAGS)
    };
    if sent < 0 {
        return Err(io::Error::last_os_error());
    }
    let sent = sent as usize;
    if sent < data.len() {
        // The descriptors went with the first part; the rest is plain bytes.
        let mut s = ManuallyDrop::new(unsafe { UnixStream::from_raw_fd(fd) });
        io::Write::write_all(&mut *s, &data[sent..])?;
    }
    Ok(())
}

/// Receives one message. `Ok(None)` is EOF at a message boundary. The
/// descriptors that rode with it come back close-on-exec.
pub(super) fn recv_msg(fd: RawFd) -> io::Result<Option<Msg>> {
    let mut head = [0u8; 5];
    let mut fds: Vec<RawFd> = Vec::new();
    let mut got = 0usize;
    while got < head.len() {
        let mut iov = libc::iovec {
            iov_base: head[got..].as_mut_ptr() as *mut libc::c_void,
            iov_len: head.len() - got,
        };
        // SAFETY: as in `send_msg`; the control buffer is large enough for
        // MAX_FDS descriptors, and every received descriptor is taken into
        // `fds` (so it is closed by whoever owns the Msg).
        let n = unsafe {
            let space = libc::CMSG_SPACE((MAX_FDS * 4) as u32) as usize;
            let mut cbuf = vec![0u8; space];
            let mut hdr: libc::msghdr = std::mem::zeroed();
            hdr.msg_iov = &mut iov;
            hdr.msg_iovlen = 1;
            hdr.msg_control = cbuf.as_mut_ptr() as *mut libc::c_void;
            hdr.msg_controllen = space as _;
            let n = libc::recvmsg(fd, &mut hdr, RECV_FLAGS);
            if n >= 0 {
                let mut c = libc::CMSG_FIRSTHDR(&hdr);
                while !c.is_null() {
                    if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                        let len = (*c).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                        let data = libc::CMSG_DATA(c) as *const RawFd;
                        for i in 0..len / 4 {
                            fds.push(std::ptr::read_unaligned(data.add(i)));
                        }
                    }
                    c = libc::CMSG_NXTHDR(&hdr, c);
                }
            }
            n
        };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            fds.iter().for_each(|&f| util::close_fd(f));
            return Err(e);
        }
        if n == 0 {
            fds.iter().for_each(|&f| util::close_fd(f));
            return if got == 0 {
                Ok(None)
            } else {
                Err(io::ErrorKind::UnexpectedEof.into())
            };
        }
        got += n as usize;
    }
    let len = u32::from_le_bytes([head[1], head[2], head[3], head[4]]) as usize;
    if len > MAX_MSG {
        fds.iter().for_each(|&f| util::close_fd(f));
        return Err(io::Error::new(io::ErrorKind::InvalidData, "handover message too large"));
    }
    let mut payload = vec![0u8; len];
    let mut s = ManuallyDrop::new(unsafe { UnixStream::from_raw_fd(fd) });
    if let Err(e) = s.read_exact(&mut payload) {
        fds.iter().for_each(|&f| util::close_fd(f));
        return Err(e);
    }
    Ok(Some(Msg {
        kind: head[0],
        payload,
        fds,
    }))
}

fn set_timeouts(s: &UnixStream) {
    let _ = s.set_nonblocking(false);
    let _ = s.set_read_timeout(Some(STEP_TIMEOUT));
    let _ = s.set_write_timeout(Some(STEP_TIMEOUT));
}

// ---------------------------------------------------------------------------
// The state that moves

/// What the old daemon knows about one client that the new one needs. The
/// frame producer, the ack state and the history cursor are NOT here: the new
/// daemon rebuilds them from `caps` as an attach does and sends a keyframe
/// (gap 6 on posh#276).
pub(super) struct ClientHandoff {
    rows: u16,
    cols: u16,
    caps: Vec<u8>,
    init_applied: bool,
    last_input_ms: u64,
    pending_in: Vec<u8>,
    pending_out: Vec<u8>,
    /// The newest frame number sent (0 for none): the new producer numbers
    /// above it. The newest of all frames queued but not yet written is in
    /// `pending_out`, so this is `current_num` after them.
    frame_num: u64,
}

/// Everything but the descriptors.
pub(super) struct State {
    name: String,
    group: String,
    socket_dir: String,
    rows: u16,
    cols: u16,
    dump: Vec<u8>,
    text: String,
    shell_pid: i32,
    kind: u8,
    info_cmd: String,
    cwd: String,
    has_status: bool,
    /// The descriptor numbers, for the exec path (inherited as they are).
    /// Empty on the SCM_RIGHTS path, where the receiver's own numbers apply.
    fds: Vec<i32>,
    clients: Vec<ClientHandoff>,
}

impl State {
    fn encode(&self) -> Vec<u8> {
        let mut w = W::default();
        w.str(&self.name);
        w.str(&self.group);
        w.str(&self.socket_dir);
        w.u16(self.rows);
        w.u16(self.cols);
        w.bytes(&self.dump);
        w.str(&self.text);
        w.u32(self.shell_pid as u32);
        w.u8(self.kind);
        w.str(&self.info_cmd);
        w.str(&self.cwd);
        w.u8(self.has_status as u8);
        w.u32(self.fds.len() as u32);
        for &f in &self.fds {
            w.u32(f as u32);
        }
        w.u32(self.clients.len() as u32);
        for c in &self.clients {
            w.u16(c.rows);
            w.u16(c.cols);
            w.bytes(&c.caps);
            w.u8(c.init_applied as u8);
            w.u64(c.last_input_ms);
            w.bytes(&c.pending_in);
            w.bytes(&c.pending_out);
            w.u64(c.frame_num);
        }
        w.0
    }

    fn decode(b: &[u8]) -> io::Result<State> {
        let mut r = R(b);
        let name = r.string()?;
        let group = r.string()?;
        let socket_dir = r.string()?;
        let rows = r.u16()?;
        let cols = r.u16()?;
        let dump = r.bytes()?.to_vec();
        let text = r.string()?;
        let shell_pid = r.u32()? as i32;
        let kind = r.u8()?;
        let info_cmd = r.string()?;
        let cwd = r.string()?;
        let has_status = r.u8()? != 0;
        let nfds = r.u32()? as usize;
        let mut fds = Vec::new();
        for _ in 0..nfds {
            fds.push(r.u32()? as i32);
        }
        let n = r.u32()? as usize;
        let mut clients = Vec::new();
        for _ in 0..n {
            clients.push(ClientHandoff {
                rows: r.u16()?,
                cols: r.u16()?,
                caps: r.bytes()?.to_vec(),
                init_applied: r.u8()? != 0,
                last_input_ms: r.u64()?,
                pending_in: r.bytes()?.to_vec(),
                pending_out: r.bytes()?.to_vec(),
                frame_num: r.u64()?,
            });
        }
        Ok(State {
            name,
            group,
            socket_dir,
            rows,
            cols,
            dump,
            text,
            shell_pid,
            kind,
            info_cmd,
            cwd,
            has_status,
            fds,
            clients,
        })
    }
}

// ---------------------------------------------------------------------------
// The old side

/// How the old daemon finished handing over.
pub(super) struct Committed {
    /// B: the control connection, kept by the caretaker to report the exit.
    conn: UnixStream,
}

/// The old daemon's end of the control socket. Held by the daemon loop only
/// when a test (or the trial) binds one.
pub(super) struct Sender {
    listener: UnixListener,
    conn: Option<UnixStream>,
    pub(super) committed: Option<Committed>,
}

/// What the loop lends the sender for one service call.
pub(super) struct View<'a> {
    pub term: &'a Terminal,
    pub clients: &'a mut Vec<ClientConn>,
    pub master: RawFd,
    pub shell_pid: i32,
    pub listener: RawFd,
    pub status: Option<RawFd>,
    pub cfg: &'a Config,
    pub name: &'a str,
    pub kind: SessionKind,
    pub info_cmd: &'a str,
    pub cwd: &'a str,
    /// Why a commit must wait or be refused right now, if it must.
    pub busy: Option<&'static str>,
}

pub(super) fn ctl_path(cfg: &Config, name: &str) -> PathBuf {
    cfg.socket_dir
        .join(format!("{}.handover", util::encode_session_name(name)))
}

impl Sender {
    /// Binds the control socket for `name` (removing a stale one).
    pub(super) fn bind(cfg: &Config, name: &str) -> io::Result<Sender> {
        let path = ctl_path(cfg, name);
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path)?;
        listener.set_nonblocking(true)?;
        Ok(Sender {
            listener,
            conn: None,
            committed: None,
        })
    }

    pub(super) fn listener_fd(&self) -> RawFd {
        self.listener.as_raw_fd()
    }

    pub(super) fn conn_fd(&self) -> Option<RawFd> {
        self.conn.as_ref().map(|c| c.as_raw_fd())
    }

    /// Serves what is ready. Returns true when the commit succeeded and the
    /// loop must stop (B only: the A commit execs and does not return).
    pub(super) fn serve(&mut self, listener_ready: bool, conn_ready: bool, v: &mut View<'_>) -> bool {
        if listener_ready {
            if let Ok((s, _)) = self.listener.accept() {
                set_timeouts(&s);
                if self.conn.is_some() {
                    let _ = send_msg(s.as_raw_fd(), msg::REFUSE, b"another successor is attached", &[]);
                } else {
                    util::log_write("info", "handover: successor connected");
                    self.conn = Some(s);
                }
            }
        }
        if !conn_ready {
            return false;
        }
        let Some(conn) = self.conn.as_ref() else {
            return false;
        };
        let fd = conn.as_raw_fd();
        let m = match recv_msg(fd) {
            Ok(Some(m)) => m,
            Ok(None) | Err(_) => {
                util::log_write("info", "handover: successor left before the commit; nothing changed");
                self.conn = None;
                return false;
            }
        };
        match m.kind {
            msg::HELLO => {
                let ok = m.payload.first() == Some(&PROTO);
                let _ = if ok {
                    send_msg(fd, msg::HELLO_ACK, env!("POSH_BUILD").as_bytes(), &[])
                } else {
                    send_msg(fd, msg::REFUSE, b"protocol number not supported", &[])
                };
            }
            msg::SNAPSHOT_REQ => {
                let mut w = W::default();
                w.u16(v.term.rows());
                w.u16(v.term.cols());
                w.bytes(&v.term.dump_vt());
                w.str(&v.term.dump_text());
                let _ = send_msg(fd, msg::SNAPSHOT, &w.0, &[]);
            }
            msg::COMMIT_FDS => {
                if let Some(why) = v.busy {
                    let _ = send_msg(fd, msg::REFUSE, why.as_bytes(), &[]);
                } else if self.commit_fds(v) {
                    return true;
                }
            }
            msg::COMMIT_EXEC => {
                if let Some(why) = v.busy {
                    let _ = send_msg(fd, msg::REFUSE, why.as_bytes(), &[]);
                } else {
                    self.commit_exec(&m.payload, v);
                }
            }
            msg::ABORT => {
                self.conn = None;
            }
            _ => {
                let _ = send_msg(fd, msg::REFUSE, b"unknown message", &[]);
            }
        }
        false
    }

    fn state_for(&self, v: &View<'_>, fds_inherited: Option<&[RawFd]>) -> State {
        State {
            name: v.name.to_string(),
            group: v.cfg.group.clone(),
            socket_dir: v.cfg.socket_dir.display().to_string(),
            rows: v.term.rows(),
            cols: v.term.cols(),
            dump: v.term.dump_vt(),
            text: v.term.dump_text(),
            shell_pid: v.shell_pid,
            kind: v.kind.to_byte(),
            info_cmd: v.info_cmd.to_string(),
            cwd: v.cwd.to_string(),
            has_status: v.status.is_some(),
            fds: fds_inherited
                .map(|f| f.to_vec())
                .unwrap_or_default(),
            clients: v
                .clients
                .iter()
                .map(|c| ClientHandoff {
                    rows: c.rows,
                    cols: c.cols,
                    caps: caps::encode_table(&c.caps),
                    init_applied: c.initialized(),
                    last_input_ms: c.last_input_ms,
                    pending_in: c.read_buf.pending().to_vec(),
                    pending_out: c.write_buf.clone(),
                    frame_num: c.producer.as_ref().map_or(0, |p| p.current_num()),
                })
                .collect(),
        }
    }

    fn fd_list(v: &View<'_>) -> Vec<RawFd> {
        let mut fds = vec![v.master, v.listener];
        fds.extend(v.status);
        fds.extend(v.clients.iter().map(|c| c.stream.as_raw_fd()));
        fds
    }

    /// B. Sends the state and the descriptors, then waits for `TAKEN`.
    fn commit_fds(&mut self, v: &mut View<'_>) -> bool {
        let fds = Self::fd_list(v);
        let state = self.state_for(v, None);
        let Some(conn) = self.conn.as_ref() else {
            return false;
        };
        let fd = conn.as_raw_fd();
        let t0 = std::time::Instant::now();
        if let Err(e) = send_msg(fd, msg::STATE, &state.encode(), &fds) {
            util::log_write("warn", &format!("handover: sending the state failed: {e}; serving on"));
            self.conn = None;
            return false;
        }
        match recv_msg(fd) {
            Ok(Some(m)) if m.kind == msg::TAKEN => {
                util::log_write(
                    "info",
                    &format!("handover: taken after {} ms; becoming the caretaker", t0.elapsed().as_millis()),
                );
                let conn = self.conn.take().expect("checked above");
                self.committed = Some(Committed { conn });
                true
            }
            other => {
                // Nothing was taken: the successor died, refused or was too
                // slow. The old daemon still owns everything and serves on.
                let why = match other {
                    Ok(Some(m)) => format!("answered {} instead of TAKEN", m.kind),
                    Ok(None) => "closed the connection".to_string(),
                    Err(e) => e.to_string(),
                };
                util::log_write("warn", &format!("handover: not taken ({why}); serving on"));
                self.conn = None;
                false
            }
        }
    }

    /// A. Writes the state to a memfd and execs the new build. Returns only
    /// if the exec did not happen; the old daemon then serves on.
    fn commit_exec(&mut self, payload: &[u8], v: &mut View<'_>) {
        let Some(conn) = self.conn.as_ref() else {
            return;
        };
        let cfd = conn.as_raw_fd();
        let mut r = R(payload);
        type ExecRequest = (String, Vec<String>, Vec<(String, String)>);
        let parsed = (|| -> io::Result<ExecRequest> {
            let exe = r.string()?;
            let n = r.u32()? as usize;
            let mut args = Vec::new();
            for _ in 0..n {
                args.push(r.string()?);
            }
            let n = r.u32()? as usize;
            let mut env = Vec::new();
            for _ in 0..n {
                env.push((r.string()?, r.string()?));
            }
            Ok((exe, args, env))
        })();
        let Ok((exe, args, env)) = parsed else {
            let _ = send_msg(cfd, msg::REFUSE, b"bad COMMIT_EXEC", &[]);
            return;
        };
        let fds = Self::fd_list(v);
        let state = self.state_for(v, Some(&fds));
        let mem = memfd();
        if mem < 0 {
            let _ = send_msg(cfd, msg::REFUSE, b"memfd_create failed", &[]);
            return;
        }
        let blob = state.encode();
        let written = {
            let mut f = ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(mem) });
            io::Write::write_all(&mut *f, &blob).is_ok()
        };
        // SAFETY: lseek on the fd we just made.
        unsafe { libc::lseek(mem, 0, libc::SEEK_SET) };
        if !written {
            util::close_fd(mem);
            let _ = send_msg(cfd, msg::REFUSE, b"cannot write the state", &[]);
            return;
        }
        let all: Vec<RawFd> = fds.iter().copied().chain([mem]).collect();
        set_cloexec(&all, false);
        let _ = send_msg(cfd, msg::EXECING, b"", &[]);
        util::log_write("info", &format!("handover: exec {exe}"));
        let mut cmd = std::process::Command::new(&exe);
        cmd.args(args.iter().skip(1));
        if let Some(a0) = args.first() {
            std::os::unix::process::CommandExt::arg0(&mut cmd, a0);
        }
        cmd.env(STATE_FD_ENV, mem.to_string());
        for (k, val) in &env {
            cmd.env(k, val);
        }
        // exec only returns on failure.
        let err = std::os::unix::process::CommandExt::exec(&mut cmd);
        util::log_write("error", &format!("handover: exec failed ({err}); serving on"));
        set_cloexec(&all, true);
        util::close_fd(mem);
        self.conn = None;
    }
}

fn set_cloexec(fds: &[RawFd], on: bool) {
    for &fd in fds {
        // SAFETY: fcntl on integer fds; a bad one is a harmless EBADF.
        unsafe {
            let cur = libc::fcntl(fd, libc::F_GETFD);
            if cur >= 0 {
                let new = if on { cur | libc::FD_CLOEXEC } else { cur & !libc::FD_CLOEXEC };
                libc::fcntl(fd, libc::F_SETFD, new);
            }
        }
    }
}

/// The environment variable that carries the memfd number into the exec'd
/// build.
pub(super) const STATE_FD_ENV: &str = "POSH_HANDOVER_STATE_FD";

/// B, the old process after `TAKEN`: closes everything but the PTY master
/// (kept, so a dying successor does not hang the shell up) and the control
/// connection, waits for the shell, reports its status, and exits. Never
/// touches the socket files: they belong to the new daemon now.
pub(super) fn become_caretaker(c: Committed, shell_pid: i32, master: RawFd) -> ! {
    util::close_inherited_fds(&[master, c.conn.as_raw_fd()]);
    let status = util::reap(shell_pid);
    let mut w = W::default();
    w.u32(status as u32);
    let _ = send_msg(c.conn.as_raw_fd(), msg::EXITED, &w.0, &[]);
    std::process::exit(0);
}

/// The new daemon's side of the caretaker: the shell's wait status.
pub(super) fn caretaker_status(conn: &UnixStream) -> Option<libc::c_int> {
    let _ = conn.set_read_timeout(Some(STEP_TIMEOUT));
    match recv_msg(conn.as_raw_fd()) {
        Ok(Some(m)) if m.kind == msg::EXITED => R(&m.payload).u32().ok().map(|s| s as libc::c_int),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// The new side

/// What the onlooker step found.
#[derive(Debug)]
pub(super) struct Verified {
    pub dump_equal: bool,
    pub text_equal: bool,
}

impl Verified {
    pub(super) fn ok(&self) -> bool {
        self.dump_equal && self.text_equal
    }
}

/// Connects to the control socket of `name`.
pub(super) fn connect(cfg: &Config, name: &str) -> io::Result<UnixStream> {
    let s = UnixStream::connect(ctl_path(cfg, name))?;
    set_timeouts(&s);
    Ok(s)
}

fn expect(conn: &UnixStream, kind: u8) -> io::Result<Msg> {
    match recv_msg(conn.as_raw_fd())? {
        Some(m) if m.kind == kind => Ok(m),
        Some(m) if m.kind == msg::REFUSE => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            String::from_utf8_lossy(&m.payload).into_owned(),
        )),
        Some(m) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("expected message {kind}, got {}", m.kind),
        )),
        None => Err(io::ErrorKind::UnexpectedEof.into()),
    }
}

/// The onlooker step: hello, snapshot, replay into a terminal of this build,
/// compare. Changes nothing in the old daemon.
pub(super) fn verify(conn: &UnixStream) -> io::Result<Verified> {
    send_msg(conn.as_raw_fd(), msg::HELLO, &[PROTO], &[])?;
    expect(conn, msg::HELLO_ACK)?;
    send_msg(conn.as_raw_fd(), msg::SNAPSHOT_REQ, b"", &[])?;
    let m = expect(conn, msg::SNAPSHOT)?;
    let mut r = R(&m.payload);
    let (rows, cols) = (r.u16()?, r.u16()?);
    let dump = r.bytes()?;
    let text = r.string()?;
    let mirror = mirror_of(rows, cols, dump);
    Ok(Verified {
        dump_equal: mirror.dump_vt() == dump,
        text_equal: mirror.dump_text() == text,
    })
}

fn mirror_of(rows: u16, cols: u16, dump: &[u8]) -> Terminal {
    let mut t = Terminal::with_scrollback(rows, cols, SCROLLBACK);
    t.process(dump);
    let _ = t.take_responses();
    t
}

/// Everything restored from a state, ready for `run_daemon`.
fn restore(st: State, fds: &[RawFd]) -> io::Result<Daemon<'static>> {
    let need = 2 + st.has_status as usize + st.clients.len();
    if fds.len() != need {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("expected {need} descriptors, got {}", fds.len()),
        ));
    }
    let (master, listener) = (fds[0], fds[1]);
    let status = st.has_status.then(|| fds[2]);
    let client_fds = &fds[2 + st.has_status as usize..];
    let cfg: &'static Config = Box::leak(Box::new(Config {
        socket_dir: PathBuf::from(&st.socket_dir),
        group: st.group.clone(),
    }));
    let term = mirror_of(st.rows, st.cols, &st.dump);
    let kind = SessionKind::from_byte(st.kind);
    // SAFETY: each descriptor was received (or inherited) for this process
    // alone, and is wrapped exactly once.
    let listener = unsafe { UnixListener::from_raw_fd(listener) };
    let status_listener = status.map(|f| unsafe { UnixListener::from_raw_fd(f) });
    let mut clients = Vec::new();
    for (h, &fd) in st.clients.iter().zip(client_fds) {
        let stream = unsafe { UnixStream::from_raw_fd(fd) };
        let _ = stream.set_nonblocking(true);
        let mut c = ClientConn::fresh(stream, kind);
        if h.init_applied {
            let mut init = ipc::encode_resize(h.rows, h.cols).to_vec();
            init.extend_from_slice(&h.caps);
            c.apply_init(&init, term.primary_scrollback_total());
            c.maybe_enable_frames();
            if let Some(p) = c.producer.as_mut() {
                p.resume_at(h.frame_num);
                c.sb_floor = term.primary_scrollback_total();
            }
            c.open_history(&term);
        } else {
            c.rows = h.rows;
            c.cols = h.cols;
        }
        c.last_input_ms = h.last_input_ms;
        c.read_buf.feed(&h.pending_in);
        c.write_buf = h.pending_out.clone();
        if h.init_applied {
            // The new daemon has no frame base the client holds: a keyframe
            // (or the flat dump for a baseline client), after whatever was
            // already on its way.
            queue_replay(&mut c, &term);
        }
        clients.push(c);
    }
    Ok(Daemon {
        cfg,
        name: st.name,
        listener,
        status_listener,
        child: PtyChild {
            master,
            pid: st.shell_pid,
        },
        term,
        clients,
        info_cmd: st.info_cmd,
        cwd: st.cwd,
        kind,
        recorder: None,
        seed: None,
        reaper: Reaper::Own,
        hand: None,
        resumed: true,
    })
}

/// B, the new daemon: asks for the commit, takes the descriptors, says
/// `TAKEN` and runs as the session's daemon. Returns only on failure before
/// `TAKEN` (the old daemon then serves on).
pub(super) fn take_over_fds(conn: UnixStream) -> io::Result<std::convert::Infallible> {
    send_msg(conn.as_raw_fd(), msg::COMMIT_FDS, b"", &[])?;
    let m = expect(&conn, msg::STATE)?;
    let st = State::decode(&m.payload)?;
    let mut d = restore(st, &m.fds)?;
    send_msg(conn.as_raw_fd(), msg::TAKEN, b"", &[])?;
    d.reaper = Reaper::Caretaker(conn);
    d.announce_new_owner();
    super::run_daemon(d)
}

/// A, the verifier's last step: asks the old daemon to exec `exe`.
/// `Ok` means the old daemon said it is exec'ing.
pub(super) fn request_exec(
    conn: &UnixStream,
    exe: &str,
    args: &[String],
    env: &[(String, String)],
) -> io::Result<()> {
    let mut w = W::default();
    w.str(exe);
    w.u32(args.len() as u32);
    args.iter().for_each(|a| w.str(a));
    w.u32(env.len() as u32);
    for (k, v) in env {
        w.str(k);
        w.str(v);
    }
    send_msg(conn.as_raw_fd(), msg::COMMIT_EXEC, &w.0, &[])?;
    expect(conn, msg::EXECING).map(|_| ())
}

/// A, the new image: reads the state from the inherited memfd and runs as the
/// session's daemon. Returns only on failure — and by then the old daemon is
/// gone (A has no way back after the exec).
pub(super) fn resume_after_exec() -> io::Result<std::convert::Infallible> {
    let mem: RawFd = std::env::var(STATE_FD_ENV)
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| io::Error::other("no state descriptor in the environment"))?;
    let mut blob = Vec::new();
    {
        let mut f = ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(mem) });
        f.read_to_end(&mut blob)?;
    }
    util::close_fd(mem);
    let st = State::decode(&blob)?;
    let fds: Vec<RawFd> = st.fds.iter().map(|&f| f as RawFd).collect();
    set_cloexec(&fds, true);
    let d = restore(st, &fds)?;
    d.announce_new_owner();
    super::run_daemon(d)
}

#[cfg(test)]
mod tests {
    //! The prototype's tests run real processes: the test binary starts itself
    //! again in a role (`role_entry`, chosen by `POSH_HP_ROLE`), so the old
    //! daemon, the new build and the viewer are separate processes, the shell
    //! is the old daemon's real child, and A really execs. In a normal test
    //! run `role_entry` returns at once.

    use std::os::unix::process::ExitStatusExt;
    use std::path::Path;
    use std::process::{Child, Command, Stdio};
    use std::time::Instant;

    use super::super::daemon_main_with;
    use super::*;
    use crate::session::ipc::{FrameBuffer, Tag};

    const ROLE: &str = "POSH_HP_ROLE";
    const TEST_PATH: &str = "session::daemon::handover::tests::role_entry";

    fn env_or_die(k: &str) -> String {
        std::env::var(k).unwrap_or_else(|_| panic!("{k} not set"))
    }

    fn role_cfg() -> (Config, String) {
        let cfg = Config {
            socket_dir: PathBuf::from(env_or_die("POSH_HP_DIR")),
            group: "hp".into(),
        };
        (cfg, env_or_die("POSH_HP_NAME"))
    }

    /// The process that a test starts in a role. Returns at once when no role
    /// is set (a normal test run).
    #[test]
    fn role_entry() {
        let Ok(role) = std::env::var(ROLE) else {
            return;
        };
        let (cfg, name) = role_cfg();
        match role.as_str() {
            "old" => {
                let listener = UnixListener::bind(cfg.socket_path(&name).unwrap()).unwrap();
                let hand = Sender::bind(&cfg, &name).unwrap();
                let cmd = std::env::var("POSH_HP_CMD").unwrap_or_else(|_| {
                    "FOO=bar; export FOO; exec sh".to_string()
                });
                daemon_main_with(
                    &cfg,
                    &name,
                    listener,
                    Some(vec!["sh".into(), "-c".into(), cmd]),
                    SessionKind::Named,
                    None,
                    Some(hand),
                );
            }
            // B: verify, then take over, retrying while the old daemon says
            // it is busy.
            "successor_b" => {
                let v = verify(&connect(&cfg, &name).unwrap()).unwrap();
                if !v.ok() {
                    eprintln!("verify failed: {v:?}");
                    std::process::exit(3);
                }
                let deadline = Instant::now() + Duration::from_secs(10);
                loop {
                    let conn = connect(&cfg, &name).unwrap();
                    match take_over_fds(conn) {
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                            std::thread::sleep(Duration::from_millis(20));
                        }
                        Err(e) => {
                            eprintln!("take over failed: {e}");
                            std::process::exit(4);
                        }
                        Ok(never) => match never {},
                    }
                }
            }
            // B, dying between STATE and TAKEN: the old daemon must go on.
            "die_after_state" => {
                let conn = connect(&cfg, &name).unwrap();
                send_msg(conn.as_raw_fd(), msg::COMMIT_FDS, b"", &[]).unwrap();
                let m = expect(&conn, msg::STATE).unwrap();
                assert!(!m.fds.is_empty());
                std::process::exit(9);
            }
            // A: verify, then ask the old daemon to exec this binary in the
            // resume role (or the named path, to test a failed exec).
            "verify_a" => {
                let conn = connect(&cfg, &name).unwrap();
                let v = verify(&conn).unwrap();
                if !v.ok() {
                    eprintln!("verify failed: {v:?}");
                    std::process::exit(3);
                }
                let exe = std::env::var("POSH_HP_EXE")
                    .unwrap_or_else(|_| std::env::current_exe().unwrap().display().to_string());
                let args: Vec<String> = [
                    "posh-resumed",
                    "--exact",
                    TEST_PATH,
                    "--nocapture",
                    "--test-threads=1",
                ]
                .map(String::from)
                .to_vec();
                let mut env = vec![(ROLE.to_string(), "resume_a".to_string())];
                if let Ok(die) = std::env::var("POSH_HP_RESUME_DIES") {
                    env.push(("POSH_HP_RESUME_DIES".into(), die));
                }
                match request_exec(&conn, &exe, &args, &env) {
                    Ok(()) => std::process::exit(0),
                    Err(e) => {
                        eprintln!("exec request failed: {e}");
                        std::process::exit(4);
                    }
                }
            }
            "verify_only" => {
                let v = verify(&connect(&cfg, &name).unwrap()).unwrap();
                std::process::exit(if v.ok() { 0 } else { 3 });
            }
            "resume_a" => {
                if std::env::var("POSH_HP_RESUME_DIES").is_ok() {
                    // A new image that fails after the exec: nothing to go
                    // back to.
                    std::process::exit(5);
                }
                match resume_after_exec() {
                    Err(e) => {
                        eprintln!("resume failed: {e}");
                        std::process::exit(5);
                    }
                    Ok(never) => match never {},
                }
            }
            other => panic!("unknown role {other}"),
        }
    }

    fn short_dir(tag: &str) -> PathBuf {
        use std::os::unix::fs::DirBuilderExt;
        let dir = PathBuf::from(format!("/tmp/posh-hp-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).unwrap();
        dir
    }

    fn spawn_role(role: &str, dir: &Path, name: &str, extra: &[(&str, &str)]) -> Child {
        // The trial (`trial`, `just debug-handover-trial`) runs the OLD
        // daemon from another build's test binary.
        let exe = match (role, std::env::var("POSH_HP_OLD_BIN")) {
            ("old", Ok(old)) => PathBuf::from(old),
            _ => std::env::current_exe().unwrap(),
        };
        let mut c = Command::new(exe);
        c.args(["--exact", TEST_PATH, "--nocapture", "--test-threads=1"])
            .env(ROLE, role)
            .env("POSH_HP_DIR", dir)
            .env("POSH_HP_NAME", name)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        for (k, v) in extra {
            c.env(k, v);
        }
        c.spawn().unwrap()
    }

    /// One scratch session: the old daemon process and the way to reach it.
    struct Session {
        dir: PathBuf,
        name: String,
        cfg: Config,
        old: Option<Child>,
    }

    impl Session {
        fn start(tag: &str, cmd: Option<&str>) -> Session {
            let dir = short_dir(tag);
            let name = "s".to_string();
            let cfg = Config {
                socket_dir: dir.clone(),
                group: "hp".into(),
            };
            let extra: Vec<(&str, &str)> = cmd.map(|c| ("POSH_HP_CMD", c)).into_iter().collect();
            let old = spawn_role("old", &dir, &name, &extra);
            let s = Session {
                dir,
                name,
                cfg,
                old: Some(old),
            };
            let deadline = Instant::now() + Duration::from_secs(10);
            while UnixStream::connect(s.socket()).is_err() || !ctl_path(&s.cfg, &s.name).exists() {
                assert!(Instant::now() < deadline, "the old daemon did not come up");
                std::thread::sleep(Duration::from_millis(20));
            }
            s
        }

        fn socket(&self) -> PathBuf {
            self.cfg.socket_path(&self.name).unwrap()
        }

        fn status_pid(&self) -> Option<u32> {
            std::fs::read_to_string(self.cfg.status_socket_path(&self.name).with_extension("pid"))
                .ok()
                .and_then(|s| s.trim().parse().ok())
        }

        fn wait_status_pid(&self, pid: u32) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while self.status_pid() != Some(pid) {
                assert!(Instant::now() < deadline, "the new owner never took the status record");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    impl Drop for Session {
        fn drop(&mut self) {
            if let Some(mut o) = self.old.take() {
                let _ = o.kill();
                let _ = o.wait();
            }
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// A baseline viewer (no capabilities): raw output into a mirror terminal.
    struct Viewer {
        stream: UnixStream,
        buf: FrameBuffer,
        mirror: Terminal,
        exit: Option<i32>,
        eof: bool,
        /// When each output chunk arrived.
        arrivals: Vec<Instant>,
        /// Frame clients: (frame number, was a keyframe), in arrival order.
        frames: Vec<(u64, bool)>,
    }

    impl Viewer {
        fn attach(sock: &Path) -> Viewer {
            Viewer::attach_with(sock, None)
        }

        /// `lossy`: a relay-style frame client (what a mux channel is).
        fn attach_with(sock: &Path, lossy: Option<()>) -> Viewer {
            let stream = UnixStream::connect(sock).unwrap();
            stream.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
            let mut init = ipc::encode_resize(24, 80).to_vec();
            if lossy.is_some() {
                let table = [caps::Cap {
                    id: caps::CAP_LOSSY,
                    payload: vec![],
                }];
                init.extend_from_slice(&caps::encode_table(&caps::own_table(&table)));
            }
            ipc::send(stream.as_raw_fd(), Tag::Init, &init).unwrap();
            Viewer {
                frames: Vec::new(),
                stream,
                buf: FrameBuffer::new(),
                mirror: Terminal::with_scrollback(24, 80, 1000),
                exit: None,
                eof: false,
                arrivals: Vec::new(),
            }
        }

        fn type_(&mut self, s: &str) {
            ipc::send(self.stream.as_raw_fd(), Tag::Input, s.as_bytes()).unwrap();
        }

        /// Reads what arrives for up to `dur`.
        fn pump(&mut self, dur: Duration) {
            let end = Instant::now() + dur;
            while Instant::now() < end && !self.eof {
                match self.buf.read_from(self.stream.as_raw_fd()) {
                    Ok(0) => self.eof = true,
                    Ok(_) => {}
                    Err(e)
                        if e.kind() == io::ErrorKind::WouldBlock
                            || e.kind() == io::ErrorKind::TimedOut => {}
                    Err(_) => self.eof = true,
                }
                while let Ok(Some(f)) = self.buf.next() {
                    match f.tag {
                        Tag::Output => {
                            self.arrivals.push(Instant::now());
                            self.mirror.process(&f.payload);
                            let _ = self.mirror.take_responses();
                        }
                        Tag::Frame => {
                            if let Ok(sf) = crate::remote::sync::ServerFrame::decode(&f.payload) {
                                let full = matches!(sf.body, crate::remote::sync::FrameBody::Full(_));
                                self.frames.push((sf.frame_num, full));
                            }
                        }
                        Tag::Exit => self.exit = ipc::decode_exit(&f.payload),
                        _ => {}
                    }
                }
            }
        }

        fn text(&self) -> String {
            self.mirror.dump_text()
        }

        fn wait_for(&mut self, needle: &str, within: Duration) -> bool {
            let end = Instant::now() + within;
            while Instant::now() < end {
                if self.text().contains(needle) {
                    return true;
                }
                self.pump(Duration::from_millis(100));
            }
            self.text().contains(needle)
        }

        /// Types `echo <tag>:$$:$FOO` and returns (pid, foo) from its output.
        fn ask(&mut self, tag: &str) -> (u32, String) {
            self.type_(&format!("echo {tag}:$$:$FOO:end\r"));
            assert!(
                self.wait_for(&format!("{tag}:"), Duration::from_secs(10)),
                "no answer for {tag}: {}",
                self.text()
            );
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                for line in self.text().lines() {
                    // The answer may follow a prompt on the same row (the shell
                    // redraws under load), so look for it anywhere in the row.
                    let key = format!("{tag}:");
                    let Some(at) = line.trim().rfind(&key) else {
                        continue;
                    };
                    let rest = &line.trim()[at + key.len()..];
                    let parts: Vec<&str> = rest.split(':').collect();
                    if parts.len() == 3 && parts[2] == "end" {
                        if let Ok(pid) = parts[0].parse() {
                            return (pid, parts[1].to_string());
                        }
                    }
                }
                assert!(Instant::now() < deadline, "no parsable answer for {tag}: {}", self.text());
                self.pump(Duration::from_millis(100));
            }
        }
    }

    fn alive(pid: i32) -> bool {
        // SAFETY: signal 0 only checks that the process exists.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    fn wait_exit(child: &mut Child, within: Duration) -> Option<std::process::ExitStatus> {
        let end = Instant::now() + within;
        while Instant::now() < end {
            if let Ok(Some(s)) = child.try_wait() {
                return Some(s);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }

    #[test]
    fn the_wire_pieces_round_trip() {
        let st = State {
            name: "n".into(),
            group: "g".into(),
            socket_dir: "/x".into(),
            rows: 24,
            cols: 80,
            dump: b"\x1b[1mhi".to_vec(),
            text: "hi".into(),
            shell_pid: 77,
            kind: 2,
            info_cmd: "sh\0-c".into(),
            cwd: "/".into(),
            has_status: true,
            fds: vec![5, 6, 7],
            clients: vec![ClientHandoff {
                rows: 30,
                cols: 100,
                caps: vec![1, 2, 3],
                init_applied: true,
                last_input_ms: 99,
                pending_in: vec![9],
                pending_out: vec![8, 8],
                frame_num: 41,
            }],
        };
        let back = State::decode(&st.encode()).unwrap();
        assert_eq!(back.encode(), st.encode());
        assert!(State::decode(&st.encode()[..20]).is_err());
    }

    #[test]
    fn descriptors_ride_a_message() {
        let (a, b) = UnixStream::pair().unwrap();
        let (r, w) = UnixStream::pair().unwrap();
        send_msg(a.as_raw_fd(), msg::STATE, b"payload", &[r.as_raw_fd(), w.as_raw_fd()]).unwrap();
        let m = recv_msg(b.as_raw_fd()).unwrap().unwrap();
        assert_eq!((m.kind, m.payload.as_slice(), m.fds.len()), (msg::STATE, &b"payload"[..], 2));
        drop(a);
        assert!(recv_msg(b.as_raw_fd()).unwrap().is_none());
        m.fds.iter().for_each(|&f| util::close_fd(f));
    }

    #[test]
    fn the_onlooker_step_sees_an_equal_screen_and_changes_nothing() {
        let s = Session::start("verify", None);
        let mut v = Viewer::attach(&s.socket());
        let (pid, foo) = v.ask("one");
        assert_eq!(foo, "bar");
        // Output that scrolls, so the dump carries scrollback.
        v.type_("seq 1 120; echo DONE1\r");
        assert!(v.wait_for("DONE1", Duration::from_secs(10)));
        let mut onlooker = spawn_role("verify_only", &s.dir, &s.name, &[]);
        let status = wait_exit(&mut onlooker, Duration::from_secs(15)).expect("onlooker hung");
        assert_eq!(status.code(), Some(0), "the new build's copy was not equal");
        // Nothing changed for the viewer: same shell, still answering.
        assert_eq!(v.ask("two"), (pid, "bar".to_string()));
    }

    #[test]
    fn b_hands_a_live_shell_to_a_new_process_and_reports_its_exit() {
        let mut s = Session::start("b-ok", None);
        let mut v = Viewer::attach(&s.socket());
        let (pid, foo) = v.ask("before");
        assert_eq!(foo, "bar");
        let old_pid = s.old.as_ref().unwrap().id();
        let mut new = spawn_role("successor_b", &s.dir, &s.name, &[]);
        s.wait_status_pid(new.id());
        // The same viewer connection, the same shell, its variables, typed input.
        assert_eq!(v.ask("after"), (pid, "bar".to_string()));
        assert_ne!(new.id(), old_pid);
        // The old process stays only as the caretaker, until the shell ends.
        assert!(alive(old_pid as i32));
        v.type_("exit 7\r");
        v.pump(Duration::from_secs(3));
        assert_eq!(v.exit, Some(7), "the exit status was not reported to the viewer");
        let st = wait_exit(&mut new, Duration::from_secs(10)).expect("new daemon did not exit");
        assert_eq!(st.code(), Some(7));
        let old = wait_exit(s.old.as_mut().unwrap(), Duration::from_secs(10)).expect("caretaker did not exit");
        assert_eq!(old.code(), Some(0));
    }

    #[test]
    fn b_a_successor_that_dies_before_taken_leaves_the_old_daemon_serving() {
        let s = Session::start("b-die", None);
        let mut v = Viewer::attach(&s.socket());
        let (pid, _) = v.ask("before");
        let mut dying = spawn_role("die_after_state", &s.dir, &s.name, &[]);
        let st = wait_exit(&mut dying, Duration::from_secs(10)).expect("hung");
        assert_eq!(st.code(), Some(9));
        // Nothing was lost: same shell, same connection, the old status record.
        assert_eq!(v.ask("after"), (pid, "bar".to_string()));
        assert_eq!(s.status_pid(), Some(s.old.as_ref().unwrap().id()));
        // And a later, healthy take-over still works.
        let mut new = spawn_role("successor_b", &s.dir, &s.name, &[]);
        s.wait_status_pid(new.id());
        assert_eq!(v.ask("later"), (pid, "bar".to_string()));
        v.type_("exit 0\r");
        wait_exit(&mut new, Duration::from_secs(10)).expect("new daemon did not exit");
    }

    #[test]
    fn b_a_successor_that_dies_after_taken_leaves_the_shell_but_not_the_session() {
        let mut s = Session::start("b-late", None);
        let mut v = Viewer::attach(&s.socket());
        let (pid, _) = v.ask("before");
        let mut new = spawn_role("successor_b", &s.dir, &s.name, &[]);
        s.wait_status_pid(new.id());
        assert_eq!(v.ask("after"), (pid, "bar".to_string()));
        new.kill().unwrap();
        let _ = new.wait();
        v.pump(Duration::from_millis(500));
        // The caretaker kept the PTY master: the shell is NOT hung up ...
        assert!(alive(pid as i32), "the shell died with the new daemon");
        // ... but nobody serves the session: the viewer was cut off and the
        // socket has no listener. This is the price of B after the hand-over.
        assert!(v.eof);
        assert!(UnixStream::connect(s.socket()).is_err());
        assert!(alive(s.old.as_ref().unwrap().id() as i32));
        // Clean up the stranded shell.
        // SAFETY: SIGKILL to the shell's own process group.
        unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
        let st = wait_exit(s.old.as_mut().unwrap(), Duration::from_secs(10)).expect("caretaker stuck");
        assert_eq!(st.code(), Some(0));
    }

    #[test]
    fn a_execs_the_new_build_in_place_and_reports_the_exit_status() {
        let mut s = Session::start("a-ok", None);
        let mut v = Viewer::attach(&s.socket());
        let (pid, foo) = v.ask("before");
        assert_eq!(foo, "bar");
        let old_pid = s.old.as_ref().unwrap().id();
        let mut ver = spawn_role("verify_a", &s.dir, &s.name, &[]);
        let st = wait_exit(&mut ver, Duration::from_secs(15)).expect("verifier hung");
        assert_eq!(st.code(), Some(0));
        s.wait_status_pid(old_pid);
        // The same process id (the shell's parent did not change), the same
        // viewer connection and shell.
        assert_eq!(v.ask("after"), (pid, "bar".to_string()));
        v.type_("exit 7\r");
        v.pump(Duration::from_secs(3));
        assert_eq!(v.exit, Some(7));
        let st = wait_exit(s.old.as_mut().unwrap(), Duration::from_secs(10)).expect("daemon did not exit");
        assert_eq!(st.code(), Some(7));
    }

    #[test]
    fn a_a_failed_exec_leaves_the_old_daemon_serving() {
        let s = Session::start("a-noexec", None);
        let mut v = Viewer::attach(&s.socket());
        let (pid, _) = v.ask("before");
        let mut ver = spawn_role("verify_a", &s.dir, &s.name, &[("POSH_HP_EXE", "/nonexistent/posh")]);
        let st = wait_exit(&mut ver, Duration::from_secs(15)).expect("verifier hung");
        assert_eq!(st.code(), Some(0), "the exec request itself is accepted");
        assert_eq!(v.ask("after"), (pid, "bar".to_string()));
        assert_eq!(s.status_pid(), Some(s.old.as_ref().unwrap().id()));
    }

    #[test]
    fn a_a_new_image_that_fails_after_the_exec_takes_the_shell_with_it() {
        let mut s = Session::start("a-late", None);
        let mut v = Viewer::attach(&s.socket());
        let (pid, _) = v.ask("before");
        let mut ver = spawn_role("verify_a", &s.dir, &s.name, &[("POSH_HP_RESUME_DIES", "1")]);
        wait_exit(&mut ver, Duration::from_secs(15)).expect("verifier hung");
        let st = wait_exit(s.old.as_mut().unwrap(), Duration::from_secs(10)).expect("daemon still there");
        assert_eq!(st.code(), Some(5));
        // The PTY master closed with the process: the shell is hung up. There
        // was no way back after the exec.
        let end = Instant::now() + Duration::from_secs(5);
        while alive(pid as i32) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        // The shell may be a zombie of init for a moment; what matters is that
        // it was signalled, which the session socket's absence also shows.
        assert!(UnixStream::connect(s.socket()).is_err() || !alive(pid as i32));
        let _ = st.signal();
    }

    /// A relay-style frame client (what every mux channel is): the new daemon
    /// must number its frames above what the client has applied, or the client
    /// drops them as stale (the posh#162 wedge), and send a keyframe.
    fn frame_client_survives(trigger: &str, tag: &str) {
        let s = Session::start(tag, None);
        let mut v = Viewer::attach_with(&s.socket(), Some(()));
        v.type_("echo before-frames\r");
        v.pump(Duration::from_millis(800));
        let before = v.frames.last().copied().expect("no frames before the hand-over").0;
        assert!(before > 0);
        let mut h = spawn_role(trigger, &s.dir, &s.name, &[]);
        wait_exit(&mut h, Duration::from_secs(15)).or_else(|| Some(Default::default()));
        v.pump(Duration::from_millis(800));
        let n = v.frames.len();
        v.type_("echo after-frames\r");
        v.pump(Duration::from_millis(800));
        assert!(v.frames.len() > n, "no frames after the hand-over");
        let after: Vec<_> = v.frames.iter().filter(|(num, _)| *num > before).collect();
        assert!(!after.is_empty(), "frames restarted below {before}: {:?}", v.frames);
        let mut prev = 0;
        for (num, _) in &v.frames {
            assert!(*num >= prev, "frame numbers went back: {:?}", v.frames);
            prev = *num;
        }
        assert!(v.frames.iter().any(|(num, full)| *num > before && *full), "no keyframe after: {:?}", v.frames);
    }

    #[test]
    fn b_a_relay_style_frame_client_keeps_its_numbering() {
        frame_client_survives("successor_b", "fc-b");
    }

    #[test]
    fn a_a_relay_style_frame_client_keeps_its_numbering() {
        frame_client_survives("verify_a", "fc-a");
    }

    // ---- under load -------------------------------------------------------

    const LOAD_LINES: u32 = 9000;

    #[derive(Debug)]
    struct LoadResult {
        /// The longest wait between two output chunks at the viewer, ms.
        max_gap_ms: u128,
        lines_missing: usize,
        lines_doubled: usize,
        exit_ok: bool,
    }

    /// The daemon's own record of every line, asked after the run over a fresh
    /// connection (`Tag::History`, the text form).
    fn history_lines(sock: &Path) -> Vec<String> {
        let stream = UnixStream::connect(sock).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        ipc::send(stream.as_raw_fd(), Tag::History, b"").unwrap();
        let mut buf = FrameBuffer::new();
        loop {
            buf.read_from(stream.as_raw_fd()).unwrap();
            if let Some(f) = buf.next().unwrap() {
                if f.tag == Tag::History {
                    return String::from_utf8_lossy(&f.payload).lines().map(|l| l.trim().to_string()).collect();
                }
            }
        }
    }

    /// A shell printing numbered lines for ~2 s; `trigger` (a role) is started
    /// when the viewer has seen line 500. `None` is the control run.
    fn run_load(tag: &str, trigger: Option<&str>, flood: bool) -> LoadResult {
        let mut s = Session::start(tag, None);
        let mut v = Viewer::attach(&s.socket());
        v.stream.set_read_timeout(Some(Duration::from_millis(5))).unwrap();
        v.ask("ready");
        // Throttled: ~2 s, a pause every 100 lines. Flood: no pause, 70
        // bytes of padding a line, the hand-over requested at once.
        let (pad, pause) = if flood {
            ("x".repeat(70), "")
        } else {
            (String::new(), "[ $((i%100)) -eq 0 ] && sleep 0.02; ")
        };
        let script = format!(
            "i=1; while [ $i -le {LOAD_LINES} ]; do echo L$i {pad}; {pause}i=$((i+1)); done; echo FIN$((1+1))\r"
        );
        v.type_(&script);
        let mut child: Option<Child> = None;
        let mut last = Instant::now();
        let mut max_gap = Duration::ZERO;
        let mut seen_arrivals = 0usize;
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut started = false;
        while !v.text().contains("FIN2") && Instant::now() < deadline {
            v.pump(Duration::from_millis(5));
            if v.arrivals.len() > seen_arrivals {
                let now = *v.arrivals.last().unwrap();
                if started {
                    max_gap = max_gap.max(now.duration_since(last));
                }
                last = now;
                seen_arrivals = v.arrivals.len();
            }
            if !started && (flood || v.text().contains("L500")) {
                started = true;
                last = Instant::now();
                if let Some(role) = trigger {
                    child = Some(spawn_role(role, &s.dir, &s.name, &[]));
                }
            }
        }
        assert!(v.text().contains("FIN2"), "the load did not finish");
        let mut lines = Vec::new();
        for l in history_lines(&s.socket()) {
            let tok = l.split_whitespace().next().unwrap_or("");
            if let Some(n) = tok.strip_prefix('L').and_then(|r| r.parse::<u32>().ok()) {
                lines.push(n);
            }
        }
        let mut missing = 0;
        let mut doubled = 0;
        let mut want = 1u32;
        for &n in &lines {
            if n == want {
                want += 1;
            } else if n < want {
                doubled += 1;
            } else {
                missing += (n - want) as usize;
                want = n + 1;
            }
        }
        missing += (LOAD_LINES + 1 - want) as usize;
        v.type_("exit 3\r");
        v.pump(Duration::from_secs(3));
        let exit_ok = v.exit == Some(3);
        if let Some(c) = child.as_mut() {
            if trigger == Some("verify_a") {
                let _ = wait_exit(c, Duration::from_secs(5));
            }
        }
        if let Some(o) = s.old.as_mut() {
            let _ = wait_exit(o, Duration::from_secs(10));
        }
        if let Some(mut c) = child {
            let _ = wait_exit(&mut c, Duration::from_secs(5));
        }
        // The hand-over really happened (the old daemon logged it).
        let log = std::fs::read_to_string(s.cfg.log_path(&s.name)).unwrap_or_default();
        let happened = match trigger {
            None => true,
            Some("verify_a") => log.contains("handover: exec") && log.contains("daemon resumed"),
            Some(_) => log.contains("handover: taken after") && log.contains("daemon resumed"),
        };
        assert!(happened, "no hand-over in the log:\n{log}");
        LoadResult {
            max_gap_ms: max_gap.as_millis(),
            lines_missing: missing,
            lines_doubled: doubled,
            exit_ok,
        }
    }

    /// The trial (posh#276 step 4), never part of the gate: `just
    /// debug-handover-trial`. Starts its own sessions (never a real one), each
    /// with a numbered-line flood running, hands each to this build, A and B
    /// alternating, from the OLD build named by `POSH_HP_OLD_BIN` (this build
    /// when unset), and gives one verdict.
    #[test]
    #[ignore = "the trial: run by `just debug-handover-trial`, on the deputy's word"]
    fn trial() {
        let n: usize = std::env::var("POSH_HP_TRIAL_SESSIONS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(4);
        let mut failures = Vec::new();
        for i in 0..n {
            let (way, role) = if i % 2 == 0 { ("A", "verify_a") } else { ("B", "successor_b") };
            for flood in [false, true] {
                let r = run_load(&format!("trial{i}{flood}"), Some(role), flood);
                let ok = r.lines_missing == 0 && r.lines_doubled == 0 && r.exit_ok;
                eprintln!("TRIAL session {i} way {way} flood {flood}: {} {r:?}", if ok { "ok" } else { "FAILED" });
                if !ok {
                    failures.push(format!("session {i} way {way} flood {flood}: {r:?}"));
                }
            }
        }
        if failures.is_empty() {
            eprintln!("TRIAL VERDICT: PASS ({} hand-overs)", n * 2);
        } else {
            eprintln!("TRIAL VERDICT: FAIL\n{}", failures.join("\n"));
            panic!("trial failed");
        }
    }

    #[test]
    #[ignore = "timing-sensitive under a loaded builder; run with --ignored (the trial runs the same load)"]
    fn under_load_a_handover_loses_and_doubles_nothing() {
        for flood in [false, true] {
            let kind = if flood { "flood" } else { "paced" };
            let control = run_load(&format!("lc{flood}"), None, flood);
            let a = run_load(&format!("la{flood}"), Some("verify_a"), flood);
            let b = run_load(&format!("lb{flood}"), Some("successor_b"), flood);
            eprintln!("MEASURE {kind} control {control:?}");
            eprintln!("MEASURE {kind} A       {a:?}");
            eprintln!("MEASURE {kind} B       {b:?}");
            for (n, r) in [("control", &control), ("A", &a), ("B", &b)] {
                assert_eq!(r.lines_missing, 0, "{kind} {n}: lines lost: {r:?}");
                assert_eq!(r.lines_doubled, 0, "{kind} {n}: lines doubled: {r:?}");
                assert!(r.exit_ok, "{kind} {n}: exit status not reported: {r:?}");
            }
            assert!(a.max_gap_ms < 2000 && b.max_gap_ms < 2000, "{a:?} {b:?}");
        }
    }
}
