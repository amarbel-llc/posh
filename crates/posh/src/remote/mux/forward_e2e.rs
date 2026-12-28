//! End-to-end tests of local TCP port forwarding (FDR 0023, RFC 0017).
//!
//! Everything between the two TCP sockets is the production code: the real
//! [`mux_loop`] (the local endpoint, owning the `-L` listeners), the real
//! `server::mux_peer_loop_with` (the remote peer, connecting to the targets),
//! real AEAD datagrams over loopback UDP, optionally through the
//! [`LossyLink`] impairment relay. Only the two ends are test fixtures: a
//! TCP client standing in for the browser, and small TCP services standing in
//! for what listens on the remote host's loopback.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use super::*;
use crate::remote::forward::ForwardSpec;
use crate::remote::loadprobe::{LinkShape, LossyLink};

/// The UDP range every test here draws its server port from (free of the
/// ranges the other in-process harnesses pin).
const UDP_PORTS: (u16, u16) = (64100, 64199);
/// The remote peer's silence timeout. Long enough that a lossy test never
/// trips it; the peer thread is left to it rather than joined.
const PEER_TIMEOUT_MS: u64 = 20_000;
const IO_TIMEOUT: Duration = Duration::from_secs(30);

fn temp_base() -> PathBuf {
    use std::os::unix::fs::DirBuilderExt;
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let base = PathBuf::from(format!("/tmp/posh-fwd-{}-{}", std::process::id(), n));
    std::fs::remove_dir_all(&base).ok();
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&base)
        .unwrap();
    base
}

/// A port nothing is listening on right now.
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn spec(local: u16, remote: u16) -> ForwardSpec {
    ForwardSpec::parse(&format!("{local}:127.0.0.1:{remote}")).unwrap()
}

fn pattern(len: usize, salt: u8) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(131).wrapping_add(salt)).collect()
}

/// A session daemon stand-in for the peer's M2 channel table: it accepts the
/// link and reads whatever the bridge sends, answering nothing. Enough for
/// the bridge to acknowledge input, which is all the latency probe needs.
fn silent_session_daemon(_target: &str) -> Result<UnixStream> {
    let (peer_side, daemon_side) = UnixStream::pair()?;
    peer_side.set_nonblocking(true)?;
    std::thread::spawn(move || {
        let mut sink = [0u8; 4096];
        let mut daemon_side = daemon_side;
        while matches!(daemon_side.read(&mut sink), Ok(n) if n > 0) {}
    });
    Ok(peer_side)
}

/// Starts a real remote peer on a fresh key; returns where to reach it.
fn start_peer(tag: &str, forward_enabled: bool) -> (SocketAddr, crate::remote::crypto::Key) {
    let base = temp_base();
    let ukey = crate::remote::crypto::Key::random();
    let (server, port) = Connection::server(UDP_PORTS, &ukey, Family::Inet).unwrap();
    let endpoint = crate::remote::agent::AgentEndpoint::new_mux(&base, tag).unwrap();
    std::thread::spawn(move || {
        crate::remote::server::mux_peer_loop_with(
            server,
            endpoint,
            PEER_TIMEOUT_MS,
            crate::remote::agent::AGENT_PEER_ACTIVE,
            &mut silent_session_daemon,
            forward_enabled,
        );
    });
    (format!("127.0.0.1:{port}").parse().unwrap(), ukey)
}

/// One endpoint under test: the real local daemon loop on a thread, wired to
/// a real remote peer, optionally through an impairment relay.
struct Rig {
    dir: PathBuf,
    key: String,
    daemon: Option<std::thread::JoinHandle<()>>,
    link: Option<LossyLink>,
}

impl Rig {
    fn start(tag: &str, shape: Option<LinkShape>, forward_enabled: bool) -> Rig {
        let (server_addr, ukey) = start_peer(tag, forward_enabled);
        let link = shape.map(|s| LossyLink::start(s, server_addr));
        let dial = link.as_ref().map_or(server_addr, LossyLink::client_addr);
        let conn = Connection::client(dial, &ukey).unwrap();
        Rig::with_daemon(tag, conn, link, WireLiveness::default(), || {
            panic!("this test never reconnects")
        })
    }

    fn with_daemon(
        tag: &str,
        conn: Connection,
        link: Option<LossyLink>,
        liveness: WireLiveness,
        mut reestablish: impl FnMut() -> Result<Connection> + Send + 'static,
    ) -> Rig {
        let dir = temp_base();
        let listener = UnixListener::bind(mux_socket_path_in(&dir, tag)).unwrap();
        let key = tag.to_string();
        let daemon = {
            let key = key.clone();
            std::thread::spawn(move || {
                // No agent source: forwarding must not depend on one, and a
                // forward hold must not need (or grant) agent service.
                mux_loop(listener, conn, None, 300, &key, &mut reestablish, liveness)
            })
        };
        Rig {
            dir,
            key,
            daemon: Some(daemon),
            link,
        }
    }

    fn forward(&self, specs: &[ForwardSpec]) -> Result<ForwardHandle> {
        ensure_forwards_conn(
            &self.dir,
            &self.key,
            &mut |_| panic!("the daemon is live; nothing to spawn"),
            Duration::from_secs(8),
            Duration::from_secs(10),
            specs,
        )
    }

    /// The daemon's `posh mux ls --raw` line.
    fn status(&self) -> String {
        let mut s = UnixStream::connect(mux_socket_path_in(&self.dir, &self.key)).unwrap();
        let (mut buf, _) = hello_handshake(&mut s, Duration::from_secs(8)).unwrap();
        s.write_all(&encode_mux_frame(MuxTag::Status, b"")).unwrap();
        let f = await_frame(&mut s, &mut buf, Duration::from_secs(8), MuxTag::StatusReply).unwrap();
        String::from_utf8(f.payload).unwrap()
    }

    fn wait_status(&self, what: &str, pred: impl Fn(&str) -> bool) -> String {
        let deadline = now_ms() + 15_000;
        loop {
            let line = self.status();
            if pred(&line) {
                return line;
            }
            assert!(now_ms() < deadline, "status never showed {what}: {line}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Every handle is gone: the daemon lingers 300 ms and exits.
    fn finish(mut self) {
        self.daemon.take().unwrap().join().unwrap();
        if let Some(mut link) = self.link.take() {
            link.stop();
        }
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

/// A one-shot HTTP/1.0 service on the "remote" loopback: answers every
/// request with `body`. Returns its port.
fn http_service(body: &'static str) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            std::thread::spawn(move || {
                stream.set_read_timeout(Some(IO_TIMEOUT)).ok();
                let mut req = Vec::new();
                let mut byte = [0u8; 1];
                while !req.ends_with(b"\r\n\r\n") {
                    match stream.read(&mut byte) {
                        Ok(1) => req.push(byte[0]),
                        _ => return,
                    }
                }
                let _ = write!(
                    stream,
                    "HTTP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    port
}

fn connect_local(port: u16) -> TcpStream {
    let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
    stream.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
    stream
}

/// A browser's request through a forward: the whole response, as text.
fn http_get(port: u16) -> String {
    let mut stream = connect_local(port);
    stream.write_all(b"GET / HTTP/1.0\r\nHost: localhost\r\n\r\n").unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).expect("the response arrives whole");
    response
}

// ---------------------------------------------------------------------------

/// The operator's case (posh#264): one invocation, two local ports, an HTTP
/// request through each returns what the remote service on that port serves.
#[test]
fn two_forwards_carry_http_requests_to_two_remote_loopback_services() {
    let rig = Rig::start("fwdtwo", None, true);
    let (svc_a, svc_b) = (http_service("served on the first port"), http_service("served on the second"));
    let (local_a, local_b) = (free_port(), free_port());
    let handle = rig.forward(&[spec(local_a, svc_a), spec(local_b, svc_b)]).unwrap();

    let a = http_get(local_a);
    assert!(a.starts_with("HTTP/1.0 200 OK"), "{a}");
    assert!(a.ends_with("served on the first port"), "{a}");
    assert!(http_get(local_b).ends_with("served on the second"));
    // Several at once, as a browser opens them.
    let workers: Vec<_> = (0..6)
        .map(|i| {
            std::thread::spawn(move || http_get(if i % 2 == 0 { local_a } else { local_b }))
        })
        .collect();
    for (i, w) in workers.into_iter().enumerate() {
        let want = if i % 2 == 0 { "first port" } else { "the second" };
        assert!(w.join().unwrap().ends_with(want));
    }

    // The forwards are held, not referenced: the endpoint stays up for them
    // and agent service stays off (FDR 0023 "-N keeps the connection, not
    // the agent").
    let line = rig.wait_status("the closed connections", |l| l.contains("fwd_channels=0"));
    assert!(line.contains("forwards=2"), "{line}");
    assert!(line.contains(" holds=1 "), "{line}");
    assert!(line.contains(" refs=0 "), "{line}");
    assert!(line.contains("linger=off"), "{line}");

    // The forwards end with their invocation: the ports are free again.
    drop(handle);
    rig.finish();
    TcpListener::bind(("127.0.0.1", local_a)).expect("the listener closed with its handle");
}

/// Megabytes in both directions at once, through 2% datagram loss, with a
/// reader that starts late: every byte arrives, in order, and both
/// half-closes are honoured. Meanwhile a keystroke on a session riding the
/// SAME connection is acknowledged promptly — the transfer does not sit in
/// front of the terminal.
#[test]
fn megabytes_cross_both_ways_under_loss_while_the_terminal_stays_responsive() {
    const UP: usize = 1024 * 1024;
    const DOWN: usize = 4 * 1024 * 1024;
    let shape = LinkShape {
        delay_ms: 5,
        loss_pct: 2.0,
        bandwidth_bytes_per_s: 0,
        queue_bytes: 0,
        seed: 11,
    };
    let rig = Rig::start("fwdbulk", Some(shape), true);

    // The remote service: reads to end of input while writing DOWN, then
    // half-closes; reports what it read.
    let service = TcpListener::bind("127.0.0.1:0").unwrap();
    let svc_port = service.local_addr().unwrap().port();
    let (got_up_tx, got_up_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let (stream, _) = service.accept().unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(120))).unwrap();
        stream.set_write_timeout(Some(Duration::from_secs(120))).unwrap();
        let mut reader = stream.try_clone().unwrap();
        let read = std::thread::spawn(move || {
            let mut got = Vec::new();
            reader.read_to_end(&mut got).map(|_| got)
        });
        let mut writer = stream;
        writer.write_all(&pattern(DOWN, 2)).unwrap();
        writer.shutdown(std::net::Shutdown::Write).unwrap();
        let _ = got_up_tx.send(read.join().unwrap());
    });

    let local = free_port();
    let handle = rig.forward(&[spec(local, svc_port)]).unwrap();
    let stream = TcpStream::connect(("127.0.0.1", local)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(120))).unwrap();
    stream.set_write_timeout(Some(Duration::from_secs(120))).unwrap();
    let mut writer = stream.try_clone().unwrap();
    let upload = std::thread::spawn(move || {
        writer.write_all(&pattern(UP, 1)).unwrap();
        writer.shutdown(std::net::Shutdown::Write).unwrap();
    });
    let download = std::thread::spawn(move || {
        // A slow start: the windows fill before anything is read.
        std::thread::sleep(Duration::from_millis(400));
        let mut reader = stream;
        let mut got = Vec::new();
        reader.read_to_end(&mut got).map(|_| got)
    });

    // The terminal, on the same connection: a session channel whose input
    // is acknowledged by the remote bridge. Each probe is re-sent on the
    // client's cadence until its acknowledgement arrives, as the real client
    // does over a lossy link.
    let session = ensure_mux_conn(
        &rig.dir,
        &rig.key,
        &mut |_| panic!("the daemon is live"),
        Duration::from_secs(8),
    )
    .unwrap();
    let mut session = session.open_session("default/typing").unwrap();
    let mut worst_ms = 0u64;
    let mut probe = 0u64;
    // Keystrokes for as long as the transfer runs: a probe counts only if
    // the download was still in progress when it was acknowledged.
    let mut during_transfer = 0u32;
    while !download.is_finished() {
        let message = sync::ClientMessage {
            flags: 0,
            caps: caps::own_table(&[]),
            acked_frame: 0,
            rows: 24,
            cols: 80,
            input_base: probe,
            input: b"k".to_vec(),
        }
        .encode();
        let sent = now_ms();
        let mut last_send = 0u64;
        loop {
            let now = now_ms();
            assert!(now - sent < 10_000, "keystroke {probe} was never acknowledged");
            if now - last_send >= 100 {
                session.send_msg(&message);
                last_send = now;
            }
            let acked = match session.next_event() {
                Some(MuxSessionEvent::Frame(body)) => sync::ServerFrame::decode(&body)
                    .is_ok_and(|f| f.input_ack > probe),
                Some(other) => panic!("the session channel ended mid-transfer: {other:?}"),
                None => false,
            };
            if acked {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        if !download.is_finished() {
            during_transfer += 1;
            worst_ms = worst_ms.max(now_ms() - sent);
        }
        probe += 1;
        std::thread::sleep(Duration::from_millis(40));
    }
    assert!(
        during_transfer >= 5,
        "only {during_transfer} keystrokes overlapped the transfer: too few to say anything"
    );

    upload.join().unwrap();
    let got_down = download.join().unwrap().expect("the download ends cleanly, not by reset");
    let got_up = got_up_rx
        .recv_timeout(Duration::from_secs(120))
        .unwrap()
        .expect("the upload ends cleanly at the service");
    assert!(got_down == pattern(DOWN, 2), "remote→local stream differs ({} bytes)", got_down.len());
    assert!(got_up == pattern(UP, 1), "local→remote stream differs ({} bytes)", got_up.len());
    assert!(
        rig.link.as_ref().unwrap().dropped() > 0,
        "the relay dropped nothing: this run proved nothing about loss"
    );
    let line = rig.status();
    assert!(!line.contains("fwd_retx=0 ") && !line.ends_with("fwd_retx=0"), "{line}");
    // Probes are re-sent every 100 ms, so a lost one costs about that; a
    // keystroke queued behind the transfer would cost seconds.
    assert!(
        worst_ms < 1_000,
        "a keystroke waited {worst_ms} ms behind the transfer"
    );
    eprintln!(
        "[forward] {during_transfer} keystrokes during the transfer, worst acknowledgement {worst_ms} ms; {line}"
    );

    drop(session);
    drop(handle);
    rig.finish();
}

/// Roaming: the client's address changes in the middle of a download. The
/// connection carries on to the last byte, and a new connection through the
/// same forward works afterwards — no restart.
#[test]
fn a_forward_survives_the_client_changing_address_mid_connection() {
    const CHUNKS: usize = 160;
    const CHUNK: usize = 4 * 1024;
    let rig = Rig::start("fwdroam", Some(LinkShape::lan()), true);

    // A service that trickles, so the roam lands mid-stream.
    let service = TcpListener::bind("127.0.0.1:0").unwrap();
    let svc_port = service.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in service.incoming() {
            let Ok(mut stream) = stream else { break };
            std::thread::spawn(move || {
                let body = pattern(CHUNKS * CHUNK, 7);
                for chunk in body.chunks(CHUNK) {
                    if stream.write_all(chunk).is_err() {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            });
        }
    });
    let local = free_port();
    let handle = rig.forward(&[spec(local, svc_port)]).unwrap();

    let mut stream = connect_local(local);
    let mut got = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    let link = rig.link.as_ref().unwrap();
    let before = link.server_facing_port();
    let mut roamed = false;
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => got.extend_from_slice(&buf[..n]),
            // A signal to the test process (any handler installed without
            // SA_RESTART) interrupts a blocking read; that is not the roam.
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => panic!("the download broke across the roam: {e}"),
        }
        if !roamed && got.len() >= CHUNKS * CHUNK / 4 {
            link.roam();
            roamed = true;
        }
    }
    assert!(roamed);
    assert_ne!(link.server_facing_port(), before, "the server now hears a new address");
    assert!(got == pattern(CHUNKS * CHUNK, 7), "the stream is whole across the roam ({} bytes)", got.len());

    // And afterwards, without restarting anything.
    let mut again = connect_local(local);
    let mut head = vec![0u8; CHUNK];
    again.read_exact(&mut head).unwrap();
    assert!(head == pattern(CHUNK, 7));

    drop((stream, again, handle));
    rig.finish();
}

/// The far end is lost for good (a long sleep, a dead remote): the endpoint
/// reconnects to a fresh peer. The connection that was open is closed — its
/// far half died — but the LISTENER stays, and a new connection through it
/// works, without restarting posh.
#[test]
fn the_listener_survives_a_rebuilt_wire_and_a_new_connection_works() {
    // An echo service that holds its connections open.
    let service = TcpListener::bind("127.0.0.1:0").unwrap();
    let svc_port = service.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in service.incoming() {
            let Ok(mut stream) = stream else { break };
            std::thread::spawn(move || {
                let mut buf = [0u8; 256];
                while let Ok(n) = stream.read(&mut buf) {
                    if n == 0 || stream.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
            });
        }
    });

    // Peer 1 sits behind a relay we can cut; peer 2 is what the reconnect
    // finds.
    let (addr1, ukey1) = start_peer("fwdwire-a", true);
    let (addr2, ukey2) = start_peer("fwdwire-b", true);
    let mut link = LossyLink::start(LinkShape::lan(), addr1);
    let conn = Connection::client(link.client_addr(), &ukey1).unwrap();
    let attempts = Arc::new(AtomicU32::new(0));
    let rig = {
        let attempts = attempts.clone();
        Rig::with_daemon(
            "fwdwire",
            conn,
            None,
            WireLiveness::with_thresholds(1_000, 1_000),
            move || {
                attempts.fetch_add(1, Ordering::Relaxed);
                Connection::client(addr2, &ukey2)
            },
        )
    };
    let local = free_port();
    let handle = rig.forward(&[spec(local, svc_port)]).unwrap();

    let mut first = connect_local(local);
    first.write_all(b"before").unwrap();
    let mut echo = [0u8; 6];
    first.read_exact(&mut echo).unwrap();
    assert_eq!(&echo, b"before", "the forward works on the first wire");

    // The wire goes dark. The endpoint's probe goes unanswered, it condemns
    // the wire and reconnects.
    link.stop();
    rig.wait_status("the reconnect", |l| {
        attempts.load(Ordering::Relaxed) >= 1 && l.contains("state=connected")
    });

    // The old connection is closed, not left hanging.
    first.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut rest = [0u8; 16];
    match first.read(&mut rest) {
        Ok(0) => {}
        Err(e) if e.kind() != std::io::ErrorKind::WouldBlock
            && e.kind() != std::io::ErrorKind::TimedOut => {}
        other => panic!("the old connection was not closed by the rebuilt wire: {other:?}"),
    }

    // A new connection through the SAME listener works.
    let mut second = connect_local(local);
    second.write_all(b"after!").unwrap();
    second.read_exact(&mut echo).unwrap();
    assert_eq!(&echo, b"after!", "a new connection works after the reconnect");
    assert!(rig.status().contains("forwards=1"), "the listener was never dropped");

    drop((first, second, handle));
    rig.finish();
}

/// A remote port nobody listens on fails that one TCP connection, with a
/// message that names it, and disturbs neither the other forward nor a
/// later connection.
#[test]
fn a_dead_remote_port_fails_that_connection_only_and_says_why() {
    let rig = Rig::start("fwddead", None, true);
    let svc = http_service("still served");
    let dead = free_port();
    let (local_ok, local_dead) = (free_port(), free_port());
    let mut handle = rig.forward(&[spec(local_ok, svc), spec(local_dead, dead)]).unwrap();

    let mut stream = connect_local(local_dead);
    let _ = stream.write_all(b"GET / HTTP/1.0\r\n\r\n");
    let mut buf = [0u8; 64];
    match stream.read(&mut buf) {
        Ok(0) => {}
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
        other => panic!("the connection to the dead port was not closed: {other:?}"),
    }
    let notice = handle
        .next_event(Duration::from_secs(10))
        .expect("the failure is reported to the invocation");
    let ForwardEvent::Notice { fatal, text } = notice else {
        panic!("expected a notice, got {notice:?}");
    };
    assert!(!fatal, "one failed connection is not the end of the forwards");
    assert!(
        text.contains(&format!("forward 127.0.0.1:{local_dead}:"))
            && text.contains(&format!("could not connect to 127.0.0.1:{dead}")),
        "{text}"
    );

    assert!(http_get(local_ok).ends_with("still served"), "the other forward is untouched");
    assert!(rig.status().contains("forwards=2"));
    drop(handle);
    rig.finish();
}

/// A local port already in use: a clear error naming the port, and NO
/// forward is set up — not even the one whose port was free.
#[test]
fn a_taken_local_port_is_an_error_naming_it_and_nothing_is_forwarded() {
    let rig = Rig::start("fwdtaken", None, true);
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let taken_port = taken.local_addr().unwrap().port();
    let free = free_port();
    let err = rig
        .forward(&[spec(free, 1), spec(taken_port, 2)])
        .err()
        .expect("a taken port fails the request")
        .to_string();
    assert!(
        err.starts_with(&format!("cannot listen on 127.0.0.1:{taken_port}: ")),
        "{err}"
    );
    let line = rig.status();
    assert!(line.contains("forwards=0") && line.contains(" holds=0 "), "{line}");
    TcpListener::bind(("127.0.0.1", free)).expect("the free port was not kept either");

    // The endpoint is unharmed: a correct request works right after.
    let svc = http_service("fine");
    let handle = rig.forward(&[spec(free_port(), svc)]).unwrap();
    drop(handle);
    rig.finish();
}

/// A far end that does not serve forwarding — an older posh-server, or one
/// whose host set POSH_TCP_FORWARD=0; on the wire the two are the same, an
/// identity with no TCP_FORWARD answer — is reported by its build, and never
/// sent a forward.
#[test]
fn a_remote_that_does_not_serve_forwarding_is_reported_by_its_build() {
    let rig = Rig::start("fwdold", None, false);
    let svc = http_service("unreachable");
    // A session ref keeps the endpoint up across the refused requests (a
    // refused request leaves nothing holding it).
    let keep = ensure_mux_conn(
        &rig.dir,
        &rig.key,
        &mut |_| panic!("the daemon is live"),
        Duration::from_secs(8),
    )
    .unwrap();

    // Asked the moment the endpoint is up, before the far end's identity can
    // have arrived: the answer waits for it, so the refusal is the request's
    // own error (nothing is announced and then withdrawn) and names the
    // build.
    let build = env!("POSH_BUILD");
    let first = free_port();
    let text = rig
        .forward(&[spec(first, svc)])
        .err()
        .expect("refused, not granted and then withdrawn")
        .to_string();
    assert!(text.contains("does not offer TCP forwarding") && text.contains(build), "{text}");
    TcpListener::bind(("127.0.0.1", first)).expect("the listener bound meanwhile was dropped");
    rig.wait_status("the far end's identity", |l| !l.contains("remote=unknown"));
    // The remote peer was never sent a forward (RFC 0017 §7).
    assert!(rig.status().contains("fwd_tx=0"));
    let local = free_port();
    let text = rig
        .forward(&[spec(local, svc)])
        .err()
        .expect("refused once the far end is known")
        .to_string();
    assert!(text.contains("does not offer TCP forwarding") && text.contains(build), "{text}");
    assert!(rig.status().contains("forwards=0"));
    TcpListener::bind(("127.0.0.1", local)).expect("nothing is listening for it");
    drop(keep);
    rig.finish();
}

/// An endpoint started by a posh that predates forwarding skips the verb and
/// never answers. The client says so instead of hanging.
#[test]
fn an_endpoint_too_old_to_forward_is_named_not_waited_on() {
    let dir = temp_base();
    let listener = UnixListener::bind(mux_socket_path_in(&dir, "fwdstale")).unwrap();
    let old_daemon = std::thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        let mut buf = MuxFrameBuffer::default();
        let mut tmp = [0u8; 256];
        loop {
            match conn.read(&mut tmp) {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.feed(&tmp[..n]),
            }
            // It knows Hello; ForwardAdd is an unknown tag its frame buffer
            // skips, exactly as a pre-forwarding daemon's does.
            while let Ok(Some(frame)) = buf.next() {
                if frame.tag == MuxTag::Hello {
                    let ack = MuxHelloAck {
                        state: MuxConnState::Connected,
                        stamp: MUX_PROTO_STAMP.to_string(),
                        key: "fwdstale".to_string(),
                        source: None,
                    };
                    conn.write_all(&encode_mux_frame(MuxTag::HelloAck, &ack.encode())).unwrap();
                }
            }
        }
    });
    let err = ensure_forwards_conn(
        &dir,
        "fwdstale",
        &mut |_| panic!("the fake daemon is live"),
        Duration::from_secs(8),
        Duration::from_millis(300),
        &[spec(free_port(), 1)],
    )
    .err()
    .expect("an endpoint that never acks is an error")
    .to_string();
    assert!(err.contains("did not answer the forward request"), "{err}");
    assert!(err.contains("older posh"), "{err}");
    old_daemon.join().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

/// The policy machine: a forward hold keeps the endpoint exactly as a
/// session ref does, and never makes agent channels serviceable.
#[test]
fn a_hold_keeps_the_endpoint_alive_without_turning_agent_service_on() {
    let mut s = MuxState::new(1_000, 0);
    s.add_hold();
    assert!(!s.serviceable(), "a hold is not a session ref");
    assert!(!s.lingering() && !s.should_exit(1_000_000), "but it keeps the endpoint");
    // A session comes and goes beside it: service follows the ref alone.
    s.add_ref();
    assert!(s.serviceable());
    s.unref(10);
    assert!(!s.serviceable());
    assert!(!s.lingering(), "the hold still keeps the endpoint after the last unref");
    s.unhold(20);
    assert!(s.lingering());
    assert!(!s.should_exit(1_019) && s.should_exit(1_020), "linger runs from the last claim");
    // The order does not matter.
    let mut s = MuxState::new(1_000, 0);
    s.add_ref();
    s.add_hold();
    s.unhold(5);
    assert!(s.serviceable() && !s.lingering());
    s.unref(7);
    assert!(s.should_exit(1_007));
}
