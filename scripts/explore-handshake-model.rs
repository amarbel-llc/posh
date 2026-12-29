// A throwaway timing model of the posh#281 handshake designs (FDR 0026),
// built and run only by `just explore-handshake-model`. NOT shipped, NOT a
// protocol implementation: it carries no cryptography. On a 0.5 to 2 s link a
// P-384 or ML-KEM operation (well under a millisecond) is invisible, so the
// model keeps only what decides the join time on a lossy link: how many
// datagrams, of which sizes, in how many flights, resent on which schedule.
//
//   hsmodel server <port> <flights>
//   hsmodel client <host:port> <flights> <dup:1|2> <resend_ms> <give_up_ms> <trials>
//
// <flights> is a comma list of COUNTxBYTES, one entry per flight, flights
// alternating client, server, client, ...; an even number of flights, so the
// last one is the server's. "1x900,1x200" is one round trip of one datagram
// each way; "1x1200,3x1000,2x800,1x100" a QUIC-shaped mutual-certificate
// handshake.
//
// Client: sends its current flight (`dup` copies of each datagram, 20 ms
// apart), and the whole flight again every resend_ms until the server's next
// flight is complete; then it sends its next flight at once. The join time is
// when the server's last flight is complete at the client.
// Server: keeps no timer. When a client flight is complete it sends its own
// next flight whole; any later datagram of a completed flight makes it send
// that answer again (a lost answer is recovered by the client's resend).
// Each client trial prints one line: `TRIAL n ms=<join|none> sent=<datagrams>`.

use std::collections::HashMap;
use std::net::UdpSocket;
use std::time::{Duration, Instant};

const HEADER: usize = 11; // flight u8, index u8, count u8, trial id u64

#[derive(Clone, Copy)]
struct Flight {
    count: u8,
    bytes: usize,
}

fn parse_flights(s: &str) -> Vec<Flight> {
    let v: Vec<Flight> = s
        .split(',')
        .map(|f| {
            let (c, b) = f.split_once('x').expect("flight is COUNTxBYTES");
            Flight {
                count: c.parse().expect("count"),
                bytes: b.parse().expect("bytes"),
            }
        })
        .collect();
    assert!(!v.is_empty() && v.len() % 2 == 0, "an even number of flights");
    v
}

fn datagram(flight: usize, index: u8, f: Flight, id: u64) -> Vec<u8> {
    let mut b = vec![0u8; f.bytes.max(HEADER)];
    b[0] = flight as u8;
    b[1] = index;
    b[2] = f.count;
    b[3..11].copy_from_slice(&id.to_le_bytes());
    b
}

fn parse(b: &[u8]) -> Option<(usize, u8, u8, u64)> {
    (b.len() >= HEADER).then(|| {
        let id = u64::from_le_bytes(b[3..11].try_into().unwrap());
        (b[0] as usize, b[1], b[2], id)
    })
}

/// Which datagrams of each flight have arrived, as one bitmap per flight.
#[derive(Default)]
struct Seen(HashMap<usize, u64>);

impl Seen {
    /// Records one datagram; true when this completes its flight.
    fn record(&mut self, flight: usize, index: u8, count: u8) -> bool {
        let full = full_mask(count);
        let m = self.0.entry(flight).or_default();
        let was_full = *m == full;
        *m |= 1u64 << index.min(63);
        !was_full && *m == full
    }
    fn complete(&self, flight: usize, count: u8) -> bool {
        self.0.get(&flight) == Some(&full_mask(count))
    }
}

fn full_mask(count: u8) -> u64 {
    if count >= 64 {
        u64::MAX
    } else {
        (1u64 << count) - 1
    }
}

fn send_flight(
    sock: &UdpSocket,
    to: Option<std::net::SocketAddr>,
    fl: &[Flight],
    i: usize,
    id: u64,
) -> u32 {
    for k in 0..fl[i].count {
        let d = datagram(i, k, fl[i], id);
        let _ = match to {
            Some(a) => sock.send_to(&d, a),
            None => sock.send(&d),
        };
    }
    u32::from(fl[i].count)
}

fn server(port: u16, fl: &[Flight]) {
    let sock = UdpSocket::bind(("127.0.0.1", port)).expect("bind");
    let mut buf = [0u8; 2048];
    let mut state: HashMap<u64, Seen> = HashMap::new();
    let (mut rx, mut tx) = (0usize, 0usize);
    loop {
        let Ok((n, from)) = sock.recv_from(&mut buf) else {
            continue;
        };
        let Some((f, idx, count, id)) = parse(&buf[..n]) else {
            continue;
        };
        if f % 2 != 0 || f + 1 >= fl.len() {
            continue;
        }
        rx += n;
        let seen = state.entry(id).or_default();
        seen.record(f, idx, count);
        if seen.complete(f, count) {
            send_flight(&sock, Some(from), fl, f + 1, id);
            tx += fl[f + 1].bytes * fl[f + 1].count as usize;
        }
        eprintln!("server: rx {rx} B, tx {tx} B");
    }
}

fn client(
    addr: &str,
    fl: &[Flight],
    dup: u32,
    resend: Duration,
    give_up: Duration,
    trials: u32,
) {
    let sock = UdpSocket::bind("127.0.0.1:0").expect("bind");
    sock.connect(addr).expect("connect");
    let mut buf = [0u8; 2048];
    for t in 1..=trials {
        let id = (u64::from(std::process::id()) << 32) | u64::from(t);
        let start = Instant::now();
        let mut seen = Seen::default();
        let mut current = 0usize; // the client flight being sent
        let mut sent = 0u32;
        let mut copies_left = dup;
        let mut next_send = start;
        let mut done = None;
        while start.elapsed() < give_up {
            let now = Instant::now();
            if now >= next_send {
                sent += send_flight(&sock, None, fl, current, id);
                copies_left = copies_left.saturating_sub(1);
                next_send = now
                    + if copies_left > 0 {
                        Duration::from_millis(20)
                    } else {
                        copies_left = dup;
                        resend
                    };
            }
            let wait = next_send.saturating_duration_since(Instant::now());
            sock.set_read_timeout(Some(wait.max(Duration::from_millis(1)))).unwrap();
            let Ok(n) = sock.recv(&mut buf) else {
                continue;
            };
            let Some((f, idx, count, rid)) = parse(&buf[..n]) else {
                continue;
            };
            if rid != id || f % 2 != 1 || f != current + 1 {
                continue; // a late answer to an earlier trial or flight
            }
            if seen.record(f, idx, count) {
                if f + 1 == fl.len() {
                    done = Some(start.elapsed());
                    break;
                }
                current = f + 1;
                copies_left = dup;
                next_send = Instant::now();
            }
        }
        match done {
            Some(d) => println!("TRIAL {t} ms={} sent={sent}", d.as_millis()),
            None => println!("TRIAL {t} ms=none sent={sent}"),
        }
        // let stragglers of this trial drain before the next one starts
        std::thread::sleep(Duration::from_millis(300));
        sock.set_read_timeout(Some(Duration::from_millis(1))).unwrap();
        while sock.recv(&mut buf).is_ok() {}
    }
}

fn arg<T: std::str::FromStr>(a: &[String], i: usize) -> T {
    a.get(i)
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("argument {i} missing or malformed; see the header"))
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    match a.get(1).map(String::as_str) {
        Some("server") => server(arg(&a, 2), &parse_flights(&a[3])),
        Some("client") => client(
            &a[2],
            &parse_flights(&a[3]),
            arg(&a, 4),
            Duration::from_millis(arg(&a, 5)),
            Duration::from_millis(arg(&a, 6)),
            arg(&a, 7),
        ),
        _ => panic!("usage: see the header of explore-handshake-model.rs"),
    }
}
