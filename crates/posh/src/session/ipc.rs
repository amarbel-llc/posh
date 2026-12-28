//! Binary IPC protocol between session daemons and clients, ported from
//! zmx's ipc.zig: each frame is a 5-byte header (1 byte tag + 4 byte
//! little-endian payload length) followed by the payload.

use std::os::fd::RawFd;

use posh_proto::caps::SessionKind;

use crate::util;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Tag {
    Input = 0,
    Output = 1,
    Resize = 2,
    Detach = 3,
    DetachAll = 4,
    Kill = 5,
    Info = 6,
    Init = 7,
    History = 8,
    Run = 9,
    Ack = 10,
    /// Daemon -> client at teardown: the shell's exit status, so an
    /// attached client can exit with the session's real code. github #18.
    Exit = 11,
    /// Daemon -> client: a posh-proto `ServerFrame` payload, used when the
    /// client negotiated frame transport instead of raw `Output`. RFC 0008.
    Frame = 12,
    /// Client -> daemon: open a transient escape-to-shell overlay (FDR 0008) in
    /// the session cwd. Empty payload; the daemon guards `overlay.is_none()` so
    /// retransmits are idempotent. The palette's "Shell out" command (FDR 0011).
    Shell = 13,
    /// Client -> daemon: acknowledge a `Tag::Frame`, for a LOSSY client whose
    /// frames the daemon does NOT self-ack (RFC 0008 §3, the Phase 3 frame
    /// relay). Payload is `acked_frame: u64` (LE) then a `flags: u8` whose bit
    /// [`FRAME_ACK_RESYNC`] (0x01) asks the daemon to drop its acked base so the
    /// next frame is a `Full`. A reliable local client never sends this — the
    /// daemon self-acks it — so this verb exists only on the relay path.
    FrameAck = 14,
    /// Client -> daemon: an RFC 0001 capability table carrying the RFC 0014
    /// unsolicited client-introspection entries (`CAP_CLIENT_IDENT`,
    /// `CAP_CLIENT_STATE`, `CAP_CLIENT_UPSTREAM`) AFTER `Tag::Init` — the relay
    /// forwards the roaming client's entries as they arrive (RFC 0014 §3) so
    /// the daemon retains the ORIGINATING client's record. Payload is
    /// `caps::encode_table`; entries the daemon does not recognize are skipped.
    ClientCaps = 15,
    /// Session-internal process -> daemon: the FDR 0012 in-place switch
    /// request (RFC 0008 §3.1). Payload is [`encode_switch_target`] (group +
    /// NUL + session). The sender is the in-session `posh attach <sibling>`,
    /// which validated the target exists before asking; the daemon routes a
    /// [`Tag::Switch`] to its most-recent-input attached client and keeps
    /// serving everything else untouched.
    SwitchRequest = 16,
    /// Daemon -> ONE attached client: re-home to the named sibling session
    /// (same [`encode_switch_target`] payload). A local client re-dials the
    /// target's socket; a relay / M2 channel re-homes its daemon-side
    /// connection (RFC 0008 §3.1). A client that predates this tag ignores
    /// it — a visible no-op, never an error.
    Switch = 17,
    /// Daemon -> client, immediately BEFORE [`Tag::Exit`]: why the session is
    /// ending (posh#194) — a `posh_proto::caps::encode_exit_cause` payload
    /// (shell exit, `posh kill`, a signal, a daemon failure). Its own record
    /// rather than a longer `Exit` payload so a client that predates it keeps
    /// decoding the 4-byte exit status; such a client skips this tag.
    ExitCause = 18,
    /// PROTOTYPE app-presented modal (`session/modal.rs`): a JSON object with
    /// an `op`, in every direction (request/probe/result/show/clear/choose).
    Modal = 19,
}

impl Tag {
    fn from_u8(b: u8) -> Option<Tag> {
        Some(match b {
            0 => Tag::Input,
            1 => Tag::Output,
            2 => Tag::Resize,
            3 => Tag::Detach,
            4 => Tag::DetachAll,
            5 => Tag::Kill,
            6 => Tag::Info,
            7 => Tag::Init,
            8 => Tag::History,
            9 => Tag::Run,
            10 => Tag::Ack,
            11 => Tag::Exit,
            12 => Tag::Frame,
            13 => Tag::Shell,
            14 => Tag::FrameAck,
            15 => Tag::ClientCaps,
            16 => Tag::SwitchRequest,
            17 => Tag::Switch,
            18 => Tag::ExitCause,
            19 => Tag::Modal,
            _ => return None,
        })
    }
}

/// The `SwitchRequest`/`Switch` payload: `group` + NUL + `session` (FDR 0012;
/// session names cannot contain NUL). The group travels explicitly so a
/// cross-group switch (`posh attach :work/dev`) re-homes into the right
/// socket directory.
pub fn encode_switch_target(group: &str, session: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(group.len() + 1 + session.len());
    out.extend_from_slice(group.as_bytes());
    out.push(0);
    out.extend_from_slice(session.as_bytes());
    out
}

/// Decode [`encode_switch_target`]; `None` on a malformed payload (no NUL, or
/// non-UTF-8 halves) — the receiver treats that as an ignorable record, per
/// the RFC 0008 §3.1 old-peer tolerance.
pub fn decode_switch_target(payload: &[u8]) -> Option<(String, String)> {
    let nul = payload.iter().position(|b| *b == 0)?;
    let group = std::str::from_utf8(&payload[..nul]).ok()?;
    let session = std::str::from_utf8(&payload[nul + 1..]).ok()?;
    if group.is_empty() || session.is_empty() {
        return None;
    }
    Some((group.to_string(), session.to_string()))
}

pub const HEADER_LEN: usize = 5;

/// Upper bound on a single frame's payload. Legitimate frames are PTY chunks
/// (a few KiB) or a `dump_vt` replay (megabytes for a large terminal with
/// deep scrollback); 64 MiB leaves generous headroom while bounding the
/// buffer a hostile/confused peer can force us to allocate. github #10.
pub const MAX_FRAME_LEN: usize = 64 * 1024 * 1024;

/// History payload format selector (single byte): vt escape stream vs
/// plain text. Encode on the client, decode in the daemon.
pub fn encode_history_format(vt: bool) -> [u8; 1] {
    [u8::from(vt)]
}

pub fn decode_history_format(payload: &[u8]) -> bool {
    payload.first() == Some(&1)
}

pub fn append_frame(buf: &mut Vec<u8>, tag: Tag, payload: &[u8]) {
    buf.push(tag as u8);
    buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    buf.extend_from_slice(payload);
}

pub fn encode_frame(tag: Tag, payload: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(HEADER_LEN + payload.len());
    append_frame(&mut buf, tag, payload);
    buf
}

pub fn send(fd: RawFd, tag: Tag, payload: &[u8]) -> std::io::Result<()> {
    // A framed IPC record must go out whole; a partial write would corrupt the
    // peer's frame stream. write_all_retry now reports bytes written, so a short
    // write (budget spent) surfaces here as an error rather than silent loss.
    let frame = encode_frame(tag, payload);
    let written = util::write_all_retry(fd, &frame, 5000)?;
    if written < frame.len() {
        return Err(std::io::ErrorKind::TimedOut.into());
    }
    Ok(())
}

/// Resize payload: rows then cols, both little-endian u16 (zmx packed struct
/// layout).
pub fn encode_resize(rows: u16, cols: u16) -> [u8; 4] {
    let mut out = [0u8; 4];
    out[..2].copy_from_slice(&rows.to_le_bytes());
    out[2..].copy_from_slice(&cols.to_le_bytes());
    out
}

pub fn decode_resize(payload: &[u8]) -> Option<(u16, u16)> {
    if payload.len() != 4 {
        return None;
    }
    let rows = u16::from_le_bytes([payload[0], payload[1]]);
    let cols = u16::from_le_bytes([payload[2], payload[3]]);
    Some((rows, cols))
}

/// Exit-status payload: the session shell's exit code, little-endian i32
/// (shell convention: WEXITSTATUS, or 128+signal when signaled).
pub fn encode_exit(code: i32) -> [u8; 4] {
    code.to_le_bytes()
}

pub fn decode_exit(payload: &[u8]) -> Option<i32> {
    Some(i32::from_le_bytes(payload.try_into().ok()?))
}

/// `Tag::FrameAck` flags bit: request a base resync. The daemon drops its acked
/// base (`FrameProducer::drop_acked_base`) so the client's next `Tag::Frame`
/// body is a `Full` keyframe. The relay forwards this from the UDP client's
/// `CLIENT_FLAG_RESYNC`.
pub const FRAME_ACK_RESYNC: u8 = 0x01;

/// `Tag::FrameAck` flags bit: turn OFF local write-buffer coalescing
/// (`caps::CAP_COALESCE`, posh#137) for this client at runtime. When set, the
/// daemon reverts the client to today's behavior — self-ack every frame in
/// `queue_frame` and append it to `write_buf` — so a wedged coalescing path can
/// be escaped from the command palette without dropping the session. Absent
/// (bit clear) means coalescing stays on (the default for a `CAP_COALESCE`
/// client). Orthogonal to [`FRAME_ACK_RESYNC`]; both may be set.
pub const FRAME_ACK_COALESCE_OFF: u8 = 0x02;

/// `Tag::FrameAck` payload: the acked frame number (u64 little-endian) then a
/// single flags byte ([`FRAME_ACK_RESYNC`] / [`FRAME_ACK_COALESCE_OFF`]).
/// Client -> daemon. Sent by a `caps::CAP_COALESCE` local client after each
/// applied `Tag::Frame` (posh#137), and by the relay on the UDP path.
pub fn encode_frame_ack(acked_frame: u64, flags: u8) -> [u8; 9] {
    let mut out = [0u8; 9];
    out[..8].copy_from_slice(&acked_frame.to_le_bytes());
    out[8] = flags;
    out
}

pub fn decode_frame_ack(payload: &[u8]) -> Option<(u64, u8)> {
    if payload.len() != 9 {
        return None;
    }
    let acked_frame = u64::from_le_bytes(payload[..8].try_into().ok()?);
    Some((acked_frame, payload[8]))
}

/// A tag space framed with this module's 5-byte header (tag byte + u32 LE
/// length): the session IPC's [`Tag`], and the mux socket's own `MuxTag`
/// (posh#153). The header codec is shared; a tag space supplies only its
/// tag decode and its payload bound.
pub trait FrameTag: Copy {
    /// Largest payload a header may announce; a larger one is an error, so a
    /// peer cannot drive unbounded buffering by claiming a huge length.
    const MAX_LEN: usize;
    /// Names the protocol in the oversize error ("frame", "mux frame").
    const LABEL: &'static str;
    /// The tag for a header's tag byte; `None` skips the frame (forward
    /// compatibility).
    fn from_tag_byte(b: u8) -> Option<Self>;
}

impl FrameTag for Tag {
    const MAX_LEN: usize = MAX_FRAME_LEN;
    const LABEL: &'static str = "frame";
    fn from_tag_byte(b: u8) -> Option<Tag> {
        Tag::from_u8(b)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaggedFrame<T> {
    pub tag: T,
    pub payload: Vec<u8>,
}

pub type Frame = TaggedFrame<Tag>;

/// Reassembles frames of one [`FrameTag`] space from a (typically
/// non-blocking) stream socket.
pub struct TaggedFrameBuffer<T> {
    buf: Vec<u8>,
    head: usize,
    tags: std::marker::PhantomData<T>,
}

pub type FrameBuffer = TaggedFrameBuffer<Tag>;

impl<T> Default for TaggedFrameBuffer<T> {
    fn default() -> Self {
        TaggedFrameBuffer {
            buf: Vec::new(),
            head: 0,
            tags: std::marker::PhantomData,
        }
    }
}

impl<T: FrameTag> TaggedFrameBuffer<T> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, data: &[u8]) {
        self.compact();
        self.buf.extend_from_slice(data);
    }

    /// Bytes received but not yet returned as a frame (a partial frame, or
    /// whole ones not yet taken). posh#276: a hand-over passes them on with
    /// the socket, so the stream stays framed across the change of owner.
    pub fn pending(&self) -> &[u8] {
        &self.buf[self.head..]
    }

    /// Reads once from the fd. Returns Ok(0) on EOF; WouldBlock propagates.
    pub fn read_from(&mut self, fd: RawFd) -> std::io::Result<usize> {
        let mut tmp = [0u8; 4096];
        let n = util::read_fd(fd, &mut tmp)?;
        if n > 0 {
            self.feed(&tmp[..n]);
        }
        Ok(n)
    }

    /// Returns the next complete frame, skipping frames with unknown tags.
    /// Errors if a header announces a payload over [`FrameTag::MAX_LEN`].
    pub fn next(&mut self) -> util::Result<Option<TaggedFrame<T>>> {
        loop {
            let avail = &self.buf[self.head..];
            if avail.len() < HEADER_LEN {
                return Ok(None);
            }
            let len = u32::from_le_bytes([avail[1], avail[2], avail[3], avail[4]]) as usize;
            if len > T::MAX_LEN {
                return Err(util::Error::Msg(format!(
                    "{} length {len} exceeds maximum {}",
                    T::LABEL,
                    T::MAX_LEN
                )));
            }
            if avail.len() < HEADER_LEN + len {
                return Ok(None);
            }
            let tag_byte = avail[0];
            let payload = avail[HEADER_LEN..HEADER_LEN + len].to_vec();
            self.head += HEADER_LEN + len;
            if let Some(tag) = T::from_tag_byte(tag_byte) {
                return Ok(Some(TaggedFrame { tag, payload }));
            }
        }
    }

    fn compact(&mut self) {
        if self.head > 0 {
            self.buf.drain(..self.head);
            self.head = 0;
        }
    }
}

// ---------------------------------------------------------------------------
// Info payload (zmx ipc.Info): fixed 528-byte record.

pub const MAX_CMD_LEN: usize = 256;
pub const MAX_CWD_LEN: usize = 256;
pub const MAX_ACTIVITY_LEN: usize = 256;
/// The fixed core record (clients, pid, cmd, cwd). A newer daemon APPENDS an
/// activity label after this core (a u16 length prefix + up to MAX_ACTIVITY_LEN
/// bytes, RFC 0013 §5); `decode` tolerates its absence so a core-only record
/// from a pre-activity daemon still decodes (label reads empty). The encoded
/// length is INFO_LEN + 2 + label for a newer record, plus one trailing
/// session-kind byte (design 2026-09-21 §1) from a kind-aware daemon.
pub const INFO_LEN: usize = 8 + 4 + 2 + 2 + MAX_CMD_LEN + MAX_CWD_LEN;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub clients: u64,
    pub pid: i32,
    pub cmd: String,
    pub cwd: String,
    /// The RFC 0013 §5 activity label (`title · process`, or empty). Appended
    /// after the fixed core on the wire; empty from a pre-activity daemon.
    pub activity: String,
    /// The session's kind (design 2026-09-21 §1), one byte appended after
    /// the activity label; `Unknown` from a daemon that predates it.
    pub kind: SessionKind,
    /// Where the session IS (ADR 0008's cascade) and which step said so,
    /// appended after the kind byte (u16 length, the directory, a source
    /// byte). `cwd` above keeps meaning where it was STARTED. `None` from a
    /// daemon that predates the cascade — "not reported", never a guess.
    pub cwd_now: Option<crate::session::cwd::Resolved>,
}

impl SessionInfo {
    /// Human-readable command for display. The wire `cmd` joins argv with NUL
    /// (github #18: lossless for arguments containing spaces — an older
    /// `posh fork` re-split it); display renders the separators as spaces.
    pub fn cmd_display(&self) -> String {
        self.cmd.replace('\0', " ")
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(INFO_LEN + 2 + MAX_ACTIVITY_LEN);
        let cmd = self.cmd.as_bytes();
        let cwd = self.cwd.as_bytes();
        let cmd_len = cmd.len().min(MAX_CMD_LEN);
        let cwd_len = cwd.len().min(MAX_CWD_LEN);
        out.extend_from_slice(&self.clients.to_le_bytes());
        out.extend_from_slice(&self.pid.to_le_bytes());
        out.extend_from_slice(&(cmd_len as u16).to_le_bytes());
        out.extend_from_slice(&(cwd_len as u16).to_le_bytes());
        out.extend_from_slice(&cmd[..cmd_len]);
        out.resize(16 + MAX_CMD_LEN, 0);
        out.extend_from_slice(&cwd[..cwd_len]);
        out.resize(INFO_LEN, 0);
        // Activity label appended after the fixed core (RFC 0013 §5). A newer
        // client's `decode` reads it; a pre-activity client that demanded
        // exactly INFO_LEN bytes ignores it (acceptable for local same-machine
        // probing — a new daemon read by an old `posh list` is not a realistic
        // local skew, unlike the old-daemon/new-client upgrade case that
        // `decode` handles).
        let act = self.activity.as_bytes();
        let act_len = act.len().min(MAX_ACTIVITY_LEN);
        out.extend_from_slice(&(act_len as u16).to_le_bytes());
        out.extend_from_slice(&act[..act_len]);
        // The session kind rides one byte after the label; a pre-kind client
        // stops reading after the label and never sees it.
        out.push(self.kind.to_byte());
        // ADR 0008: the cascade's answer after the kind byte; a pre-cascade
        // client stops at the kind and never sees it.
        if let Some(now) = &self.cwd_now {
            let dir = now.dir.as_bytes();
            let dir_len = dir.len().min(MAX_CWD_LEN);
            out.extend_from_slice(&(dir_len as u16).to_le_bytes());
            out.extend_from_slice(&dir[..dir_len]);
            out.push(now.source.to_byte());
        }
        out
    }

    pub fn decode(payload: &[u8]) -> Option<SessionInfo> {
        if payload.len() < INFO_LEN {
            return None;
        }
        let clients = u64::from_le_bytes(payload[0..8].try_into().ok()?);
        let pid = i32::from_le_bytes(payload[8..12].try_into().ok()?);
        let cmd_len =
            (u16::from_le_bytes(payload[12..14].try_into().ok()?) as usize).min(MAX_CMD_LEN);
        let cwd_len =
            (u16::from_le_bytes(payload[14..16].try_into().ok()?) as usize).min(MAX_CWD_LEN);
        let cmd = String::from_utf8_lossy(&payload[16..16 + cmd_len]).into_owned();
        let cwd_start = 16 + MAX_CMD_LEN;
        let cwd = String::from_utf8_lossy(&payload[cwd_start..cwd_start + cwd_len]).into_owned();
        // The activity label (RFC 0013 §5) is appended after the fixed core by a
        // newer daemon; a pre-activity record ends at INFO_LEN and reads empty.
        // The session kind (design 2026-09-21 §1) is one byte after the
        // label; absent from a pre-kind daemon and read as `Unknown`.
        let tail = &payload[INFO_LEN..];
        let (activity, kind, cwd_now) = if tail.len() >= 2 {
            let len = (u16::from_le_bytes([tail[0], tail[1]]) as usize).min(MAX_ACTIVITY_LEN);
            if tail.len() >= 2 + len {
                let activity = String::from_utf8_lossy(&tail[2..2 + len]).into_owned();
                let kind = tail
                    .get(2 + len)
                    .copied()
                    .map(SessionKind::from_byte)
                    .unwrap_or_default();
                // ADR 0008: after the kind byte, the cascade's answer; a
                // missing or torn tail reads as not reported.
                (activity, kind, decode_cwd_now(tail.get(3 + len..).unwrap_or(&[])))
            } else {
                (String::new(), SessionKind::Unknown, None)
            }
        } else {
            (String::new(), SessionKind::Unknown, None)
        };
        Some(SessionInfo {
            clients,
            pid,
            cmd,
            cwd,
            activity,
            kind,
            cwd_now,
        })
    }
}

/// The `cwd_now` tail: u16 length, the directory, one source byte. `None`
/// for an empty or torn tail.
fn decode_cwd_now(t: &[u8]) -> Option<crate::session::cwd::Resolved> {
    let len = (u16::from_le_bytes([*t.first()?, *t.get(1)?]) as usize).min(MAX_CWD_LEN);
    let dir = t.get(2..2 + len)?;
    let source = crate::session::cwd::Source::from_byte(*t.get(2 + len)?);
    Some(crate::session::cwd::Resolved {
        dir: String::from_utf8_lossy(dir).into_owned(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::cwd::{Resolved, Source};

    #[test]
    fn exit_status_roundtrip() {
        assert_eq!(decode_exit(&encode_exit(0)), Some(0));
        assert_eq!(decode_exit(&encode_exit(7)), Some(7));
        assert_eq!(decode_exit(&encode_exit(128 + 9)), Some(137));
        assert_eq!(decode_exit(b""), None);
        assert_eq!(decode_exit(b"abc"), None);
        // And through the frame layer.
        let mut buf = FrameBuffer::new();
        buf.feed(&encode_frame(Tag::Exit, &encode_exit(7)));
        let frame = buf.next().unwrap().unwrap();
        assert_eq!(frame.tag, Tag::Exit);
        assert_eq!(decode_exit(&frame.payload), Some(7));
    }

    #[test]
    fn frame_tag_roundtrips() {
        let f = encode_frame(Tag::Frame, b"abc");
        let mut fb = FrameBuffer::new();
        fb.feed(&f);
        let got = fb.next().unwrap().unwrap();
        assert_eq!(got.tag, Tag::Frame);
        assert_eq!(got.payload, b"abc");
    }

    #[test]
    fn shell_tag_roundtrips() {
        // Client -> daemon escape-to-shell trigger (FDR 0008 / FDR 0011): empty
        // payload, round-trips through the frame layer like the other tags.
        let f = encode_frame(Tag::Shell, b"");
        let mut fb = FrameBuffer::new();
        fb.feed(&f);
        let got = fb.next().unwrap().unwrap();
        assert_eq!(got.tag, Tag::Shell);
        assert!(got.payload.is_empty());
    }

    #[test]
    fn frame_ack_roundtrips() {
        // The lossy-client ack (RFC 0008 §3): acked frame number + a flags byte,
        // round-tripping both through the payload codec and the frame layer.
        assert_eq!(decode_frame_ack(&encode_frame_ack(0, 0)), Some((0, 0)));
        assert_eq!(
            decode_frame_ack(&encode_frame_ack(42, FRAME_ACK_RESYNC)),
            Some((42, FRAME_ACK_RESYNC))
        );
        assert_eq!(
            decode_frame_ack(&encode_frame_ack(u64::MAX, 0xff)),
            Some((u64::MAX, 0xff))
        );
        // Wrong lengths are rejected (not 9 bytes).
        assert_eq!(decode_frame_ack(b""), None);
        assert_eq!(decode_frame_ack(&[0u8; 8]), None);
        assert_eq!(decode_frame_ack(&[0u8; 10]), None);
        // And through the frame layer.
        let mut buf = FrameBuffer::new();
        buf.feed(&encode_frame(Tag::FrameAck, &encode_frame_ack(7, FRAME_ACK_RESYNC)));
        let frame = buf.next().unwrap().unwrap();
        assert_eq!(frame.tag, Tag::FrameAck);
        assert_eq!(decode_frame_ack(&frame.payload), Some((7, FRAME_ACK_RESYNC)));
    }

    #[test]
    fn frame_roundtrip() {
        let mut buf = FrameBuffer::new();
        let mut wire = encode_frame(Tag::Input, b"hello");
        wire.extend_from_slice(&encode_frame(Tag::Detach, b""));
        buf.feed(&wire);
        assert_eq!(
            buf.next().unwrap(),
            Some(Frame {
                tag: Tag::Input,
                payload: b"hello".to_vec()
            })
        );
        assert_eq!(
            buf.next().unwrap(),
            Some(Frame {
                tag: Tag::Detach,
                payload: vec![]
            })
        );
        assert_eq!(buf.next().unwrap(), None);
    }

    #[test]
    fn frame_split_delivery() {
        let wire = encode_frame(Tag::Output, b"abcdef");
        let mut buf = FrameBuffer::new();
        // Deliver one byte at a time; the frame appears only when complete.
        for (i, b) in wire.iter().enumerate() {
            buf.feed(&[*b]);
            if i < wire.len() - 1 {
                assert_eq!(buf.next().unwrap(), None);
            }
        }
        assert_eq!(
            buf.next().unwrap(),
            Some(Frame {
                tag: Tag::Output,
                payload: b"abcdef".to_vec()
            })
        );
    }

    #[test]
    fn oversize_frame_length_is_rejected() {
        // A header claiming a payload past MAX_FRAME_LEN must error rather
        // than buffer toward it. github #10.
        let mut wire = vec![Tag::Output as u8];
        wire.extend_from_slice(&u32::MAX.to_le_bytes());
        let mut buf = FrameBuffer::new();
        buf.feed(&wire);
        assert!(buf.next().is_err());
    }

    #[test]
    fn switch_target_roundtrips_and_rejects_malformed() {
        // FDR 0012 / RFC 0008 §3.1: group + NUL + session, both halves
        // required. Malformed payloads decode to None (ignorable record).
        assert_eq!(
            decode_switch_target(&encode_switch_target("default", "dev")),
            Some(("default".into(), "dev".into()))
        );
        assert_eq!(
            decode_switch_target(&encode_switch_target("work", "s-1")),
            Some(("work".into(), "s-1".into()))
        );
        assert_eq!(decode_switch_target(b"no-nul"), None);
        assert_eq!(decode_switch_target(b"\0name"), None); // empty group
        assert_eq!(decode_switch_target(b"grp\0"), None); // empty session
        assert_eq!(decode_switch_target(b""), None);
        // And through the frame layer.
        let mut buf = FrameBuffer::new();
        buf.feed(&encode_frame(
            Tag::Switch,
            &encode_switch_target("default", "s-2"),
        ));
        let frame = buf.next().unwrap().unwrap();
        assert_eq!(frame.tag, Tag::Switch);
        assert_eq!(
            decode_switch_target(&frame.payload),
            Some(("default".into(), "s-2".into()))
        );
    }

    #[test]
    fn unknown_tag_skipped() {
        let mut wire = vec![0xEEu8];
        wire.extend_from_slice(&3u32.to_le_bytes());
        wire.extend_from_slice(&b"junk"[..3]);
        wire.extend_from_slice(&encode_frame(Tag::Ack, b"ok"));
        let mut buf = FrameBuffer::new();
        buf.feed(&wire);
        assert_eq!(
            buf.next().unwrap(),
            Some(Frame {
                tag: Tag::Ack,
                payload: b"ok".to_vec()
            })
        );
    }

    #[test]
    fn resize_roundtrip() {
        let bytes = encode_resize(48, 120);
        assert_eq!(decode_resize(&bytes), Some((48, 120)));
        assert_eq!(decode_resize(b"xy"), None);
    }

    #[test]
    fn info_roundtrip() {
        let info = SessionInfo {
            clients: 3,
            pid: 4242,
            cmd: "htop -d 10".to_string(),
            cwd: "/home/user/project".to_string(),
            activity: "htop".to_string(),
            kind: SessionKind::Named,
            cwd_now: None,
        };
        let bytes = info.encode();
        assert_eq!(bytes.len(), INFO_LEN + 2 + "htop".len() + 1);
        assert_eq!(SessionInfo::decode(&bytes), Some(info));
    }

    #[test]
    fn info_kind_roundtrip() {
        let info = SessionInfo {
            clients: 0,
            pid: 1,
            cmd: "bash".to_string(),
            cwd: String::new(),
            activity: String::new(),
            kind: SessionKind::Anonymous,
            cwd_now: None,
        };
        let bytes = info.encode();
        // core + (u16 len + 0 activity bytes) + 1 kind byte
        assert_eq!(bytes.len(), INFO_LEN + 2 + 1);
        assert_eq!(SessionInfo::decode(&bytes).unwrap().kind, SessionKind::Anonymous);
    }

    #[test]
    fn info_decodes_pre_kind_record_as_unknown() {
        // A daemon with the activity tail but no kind byte (2026-09 builds).
        let info = SessionInfo {
            clients: 0,
            pid: 1,
            cmd: "bash".to_string(),
            cwd: String::new(),
            activity: "vim".to_string(),
            kind: SessionKind::Named,
            cwd_now: None,
        };
        let mut bytes = info.encode();
        bytes.truncate(INFO_LEN + 2 + "vim".len());
        let decoded = SessionInfo::decode(&bytes).unwrap();
        assert_eq!(decoded.activity, "vim");
        assert_eq!(decoded.kind, SessionKind::Unknown);
    }

    #[test]
    fn cmd_wire_form_preserves_spaced_arguments() {
        // The wire form NUL-joins argv so an argument with spaces survives
        // the round-trip losslessly. github #18.
        let argv = vec![
            "vim".to_string(),
            "a b.txt".to_string(),
            "--cmd=set ai".to_string(),
        ];
        let info = SessionInfo {
            clients: 0,
            pid: 1,
            cmd: argv.join("\0"),
            cwd: String::new(),
            activity: String::new(),
            kind: SessionKind::Unknown,
            cwd_now: None,
        };
        let decoded = SessionInfo::decode(&info.encode()).unwrap();
        assert_eq!(decoded.cmd.split('\0').collect::<Vec<_>>(), argv);
        assert_eq!(decoded.cmd_display(), "vim a b.txt --cmd=set ai");
    }

    #[test]
    fn info_truncates_long_fields() {
        let info = SessionInfo {
            clients: 0,
            pid: 1,
            cmd: "x".repeat(400),
            cwd: "y".repeat(300),
            activity: "z".repeat(400),
            kind: SessionKind::Unknown,
            cwd_now: None,
        };
        let decoded = SessionInfo::decode(&info.encode()).unwrap();
        assert_eq!(decoded.cmd.len(), MAX_CMD_LEN);
        assert_eq!(decoded.cwd.len(), MAX_CWD_LEN);
        assert_eq!(decoded.activity.len(), MAX_ACTIVITY_LEN);
    }

    #[test]
    fn info_activity_roundtrip() {
        let info = SessionInfo {
            clients: 0,
            pid: 1,
            cmd: "bash".to_string(),
            cwd: String::new(),
            activity: "~/notes · vim".to_string(),
            kind: SessionKind::Unknown,
            cwd_now: None,
        };
        assert_eq!(
            SessionInfo::decode(&info.encode()).unwrap().activity,
            "~/notes · vim"
        );
    }

    #[test]
    fn info_decodes_legacy_core_without_activity() {
        // A pre-activity daemon (RFC 0013 §5) sends exactly the fixed core; a
        // newer client must still decode it, with an empty activity label.
        let info = SessionInfo {
            clients: 1,
            pid: 7,
            cmd: "bash".to_string(),
            cwd: "/tmp".to_string(),
            activity: "dropped".to_string(),
            kind: SessionKind::Unknown,
            cwd_now: None,
        };
        let mut core = info.encode();
        core.truncate(INFO_LEN); // drop the appended activity, as an old daemon would
        let decoded = SessionInfo::decode(&core).unwrap();
        assert_eq!(decoded.activity, "");
        assert_eq!(decoded.cmd, "bash");
        assert_eq!(decoded.cwd, "/tmp");
    }

    /// ADR 0008: the cascade's answer and its source ride after the kind
    /// byte; `cwd` keeps meaning the START directory, untouched.
    #[test]
    fn info_cwd_now_roundtrips_after_the_kind_byte() {
        let info = SessionInfo {
            clients: 0,
            pid: 1,
            cmd: "bash".to_string(),
            cwd: "/start".to_string(),
            activity: "vim".to_string(),
            kind: SessionKind::Named,
            cwd_now: Some(Resolved { dir: "/w/repo".into(), source: Source::Osc7 }),
        };
        let bytes = info.encode();
        assert_eq!(bytes.len(), INFO_LEN + 2 + "vim".len() + 1 + 2 + "/w/repo".len() + 1);
        let decoded = SessionInfo::decode(&bytes).unwrap();
        assert_eq!(decoded, info);
        assert_eq!(decoded.cwd, "/start", "cwd still means where it started");
    }

    /// A daemon that predates the cascade sends no tail after the kind byte;
    /// its cwd_now is "not reported", never a guess.
    #[test]
    fn info_decodes_a_pre_cascade_record_as_not_reported() {
        let info = SessionInfo {
            clients: 0,
            pid: 1,
            cmd: "bash".to_string(),
            cwd: "/start".to_string(),
            activity: String::new(),
            kind: SessionKind::Named,
            cwd_now: None,
        };
        let bytes = info.encode();
        assert_eq!(bytes.len(), INFO_LEN + 2 + 1, "None appends nothing");
        let decoded = SessionInfo::decode(&bytes).unwrap();
        assert_eq!(decoded.cwd_now, None);
        assert_eq!(decoded.kind, SessionKind::Named);
        // A truncated tail (length without its bytes) is also not reported.
        let mut torn = bytes.clone();
        torn.extend_from_slice(&9u16.to_le_bytes());
        torn.extend_from_slice(b"/sho");
        assert_eq!(SessionInfo::decode(&torn).unwrap().cwd_now, None);
    }

    /// The directory is capped like `cwd`.
    #[test]
    fn info_cwd_now_is_capped() {
        let info = SessionInfo {
            clients: 0,
            pid: 1,
            cmd: String::new(),
            cwd: String::new(),
            activity: String::new(),
            kind: SessionKind::Unknown,
            cwd_now: Some(Resolved { dir: "d".repeat(400), source: Source::Kernel }),
        };
        let decoded = SessionInfo::decode(&info.encode()).unwrap().cwd_now.unwrap();
        assert_eq!((decoded.dir.len(), decoded.source), (MAX_CWD_LEN, Source::Kernel));
    }
}
