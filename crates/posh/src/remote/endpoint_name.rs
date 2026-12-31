//! The canonical identity of an ssh destination, for the mux endpoint's key
//! (posh#293).
//!
//! `posh box:x` and `posh box.example.net:x` name one machine, and used to
//! start two endpoints: two connections, two remote halves. The key is now
//! made from what ssh and the system resolver say the destination MEANS:
//!
//! 1. `ssh -G` gives the effective user, host name and port, and the other
//!    settings that change where or how the connection goes;
//! 2. the system resolver gives the host name's canonical (fully qualified)
//!    name. No address is compared: two machines can share one address and
//!    one machine can have several;
//! 3. the key is user, fully qualified name and port, plus a short digest of
//!    those other settings, so two aliases with a different proxy, identity
//!    or host-key alias stay apart.
//!
//! DOUBT SPLITS. A wrong split costs a second connection; a wrong merge
//! would open a window on the wrong machine. Any step that gives no answer
//! within [`LOOKUP_BOUND`] (or no ssh on PATH, or an unparseable dump) yields
//! `None`, and the caller keys by the typed name exactly as before.
//!
//! The lookups are injected into [`canonicalize`] so every rule is tested
//! without a network or an ssh binary.

use std::io::Read as _;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

/// How long each lookup (`ssh -G`, the resolver) may take before the key is
/// made from the typed name, as it was before posh#293.
pub(crate) const LOOKUP_BOUND: Duration = Duration::from_millis(1000);

/// The `ssh -G` settings that change WHERE or HOW a connection goes, besides
/// the user, host name and port that the key carries itself. Two spellings
/// that differ in any of these stay on two endpoints. Documented in posh(1)
/// under `mux`.
pub(crate) const KEYED_SETTINGS: &[&str] = &[
    "proxyjump",
    "proxycommand",
    "identityfile",
    "identityagent",
    "identitiesonly",
    "certificatefile",
    "hostkeyalias",
];

/// What `ssh -G` said, reduced to what the key needs.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct SshView {
    pub user: Option<String>,
    pub hostname: Option<String>,
    pub port: Option<u16>,
    /// The [`KEYED_SETTINGS`] lines, as `name value`, in dump order.
    pub settings: Vec<String>,
}

/// Parse the `key value` lines of an `ssh -G` dump. Unknown lines are
/// ignored; a missing field stays `None`, which makes [`canonicalize`] doubt.
pub(crate) fn parse_ssh_g(dump: &str) -> SshView {
    let mut view = SshView::default();
    for line in dump.lines() {
        let Some((key, value)) = line.split_once(' ') else {
            continue;
        };
        let (key, value) = (key.to_ascii_lowercase(), value.trim());
        if value.is_empty() {
            continue;
        }
        match key.as_str() {
            "user" => view.user = Some(value.to_string()),
            "hostname" => view.hostname = Some(value.to_string()),
            "port" => view.port = value.parse().ok(),
            k if KEYED_SETTINGS.contains(&k) => view.settings.push(format!("{k} {value}")),
            _ => {}
        }
    }
    view
}

/// The canonical identity of a destination: what the key is made of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Canon {
    pub user: String,
    /// The fully qualified host name, lower-cased.
    pub fqdn: String,
    pub port: u16,
    /// Digest of the [`KEYED_SETTINGS`], so differing settings stay apart.
    pub digest: u32,
}

impl Canon {
    /// The host part of the endpoint key: `fqdn`, then `-p<port>` when the
    /// port is not 22, then the settings digest.
    pub(crate) fn host_slug(&self) -> String {
        let mut s = self.fqdn.clone();
        if self.port != 22 {
            s.push_str(&format!("-p{}", self.port));
        }
        s.push_str(&format!("-{:08x}", self.digest));
        s
    }

    /// The `user@fqdn[:port]` shown by `posh mux ls`.
    pub(crate) fn display(&self) -> String {
        if self.port == 22 {
            format!("{}@{}", self.user, self.fqdn)
        } else {
            format!("{}@{}:{}", self.user, self.fqdn, self.port)
        }
    }
}

/// FNV-1a over the settings, folded to 32 bits. Not a security boundary: the
/// digest only keeps two differently configured aliases of one machine on
/// two endpoints, and a collision merely merges two aliases of ONE machine.
fn settings_digest(settings: &[String]) -> u32 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in settings.join("\n").bytes() {
        h ^= u64::from(byte);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    ((h >> 32) ^ h) as u32
}

/// The pure core: the canonical identity from an `ssh -G` view and the
/// resolver's canonical name for its host name. `None` when anything is
/// missing — the caller then splits (keys by the typed name).
pub(crate) fn canonicalize(view: &SshView, canonical_name: Option<&str>) -> Option<Canon> {
    let user = view.user.clone().filter(|u| !u.is_empty())?;
    view.hostname.as_ref().filter(|h| !h.is_empty())?;
    let fqdn = canonical_name?.trim().trim_end_matches('.').to_ascii_lowercase();
    if fqdn.is_empty() {
        return None;
    }
    Some(Canon {
        user,
        fqdn,
        port: view.port.unwrap_or(22),
        digest: settings_digest(&view.settings),
    })
}

/// The canonical identity of a typed `[user@]host`, asking `ssh -G` and the
/// system resolver, each bounded by [`LOOKUP_BOUND`]. `ssh_config` is an
/// optional `-F` file (tests; production passes `None`).
pub(crate) fn lookup(dest: &str, ssh_config: Option<&std::path::Path>) -> Option<Canon> {
    let dump = ssh_g(dest, ssh_config, LOOKUP_BOUND)?;
    let view = parse_ssh_g(&dump);
    let name = canonical_host_name(view.hostname.as_deref()?, LOOKUP_BOUND)?;
    canonicalize(&view, Some(&name))
}

/// [`lookup`] remembered for this process, answers and doubts alike: one
/// open asks for the key several times (the cold seed, the ensure, the
/// endpoint's client id), and the lookups are paid once.
pub(crate) fn lookup_cached(dest: &str) -> Option<Canon> {
    static MEMO: std::sync::Mutex<Vec<(String, Option<Canon>)>> =
        std::sync::Mutex::new(Vec::new());
    if let Some((_, hit)) = MEMO
        .lock()
        .ok()
        .and_then(|m| m.iter().find(|(d, _)| d == dest).cloned())
    {
        return hit;
    }
    let answer = lookup(dest, None);
    if let Ok(mut memo) = MEMO.lock() {
        memo.push((dest.to_string(), answer.clone()));
    }
    answer
}

/// `ssh -G -- dest`, killed after `bound`. `None` on any failure.
fn ssh_g(dest: &str, config: Option<&std::path::Path>, bound: Duration) -> Option<String> {
    let mut cmd = Command::new("ssh");
    cmd.arg("-G");
    if let Some(path) = config {
        cmd.arg("-F").arg(path);
    }
    let mut child = cmd
        .arg("--")
        .arg(dest)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut out = String::new();
        let _ = stdout.read_to_string(&mut out);
        let _ = tx.send(out);
    });
    match rx.recv_timeout(bound) {
        Ok(out) => child
            .wait()
            .ok()
            .filter(|status| status.success())
            .map(|_| out),
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            None
        }
    }
}

/// The resolver's canonical name for `host` (getaddrinfo with
/// `AI_CANONNAME`, which honours search domains and `/etc/hosts`), or `None`
/// when it has none or does not answer within `bound`. A lookup that is still
/// blocked when the bound passes is left to finish on its own thread.
fn canonical_host_name(host: &str, bound: Duration) -> Option<String> {
    let host = host.to_string();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(getaddrinfo_canonname(&host));
    });
    rx.recv_timeout(bound).ok().flatten()
}

fn getaddrinfo_canonname(host: &str) -> Option<String> {
    let c_host = std::ffi::CString::new(host).ok()?;
    // SAFETY: an all-zero addrinfo is a valid "no hints" value; we then set
    // only the two fields getaddrinfo(3) reads.
    let mut hints: libc::addrinfo = unsafe { std::mem::zeroed() };
    hints.ai_flags = libc::AI_CANONNAME;
    hints.ai_socktype = libc::SOCK_STREAM;
    let mut res: *mut libc::addrinfo = std::ptr::null_mut();
    // SAFETY: c_host is NUL-terminated and outlives the call; hints and res
    // are valid for the call; res is freed below on success.
    let rc = unsafe { libc::getaddrinfo(c_host.as_ptr(), std::ptr::null(), &hints, &mut res) };
    if rc != 0 || res.is_null() {
        return None;
    }
    // SAFETY: res is a valid list head returned by getaddrinfo; ai_canonname
    // is NUL-terminated when non-null; freeaddrinfo releases the list once.
    let name = unsafe {
        let p = (*res).ai_canonname;
        let name = (!p.is_null())
            .then(|| std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned());
        libc::freeaddrinfo(res);
        name
    };
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dump(user: &str, host: &str, port: u16, extra: &str) -> String {
        format!("user {user}\nhostname {host}\nport {port}\nforwardagent no\n{extra}")
    }

    fn canon(d: &str, name: Option<&str>) -> Option<Canon> {
        canonicalize(&parse_ssh_g(d), name)
    }

    #[test]
    fn the_short_and_the_full_name_of_one_machine_give_one_identity() {
        // `ssh -G box` and `ssh -G box.example.net` both say hostname = what
        // was typed; the resolver canonicalises both to the full name.
        let short = canon(&dump("me", "box", 22, ""), Some("box.example.net"));
        let full = canon(
            &dump("me", "box.example.net", 22, ""),
            Some("Box.Example.Net."),
        );
        assert!(short.is_some());
        assert_eq!(short, full, "case and a trailing dot do not split");
    }

    #[test]
    fn another_port_or_user_or_machine_is_another_identity() {
        let base = canon(&dump("me", "box", 22, ""), Some("box.example.net")).unwrap();
        let port = canon(&dump("me", "box", 2222, ""), Some("box.example.net")).unwrap();
        let user = canon(&dump("you", "box", 22, ""), Some("box.example.net")).unwrap();
        let other = canon(&dump("me", "crate", 22, ""), Some("crate.example.net")).unwrap();
        for (what, c) in [("port", &port), ("user", &user), ("machine", &other)] {
            assert_ne!(base, *c, "{what} must split");
            // The user rides the key's own prefix (mux::endpoint_key_from),
            // not the host slug.
            if what != "user" {
                assert_ne!(base.host_slug(), c.host_slug(), "{what} must split the key");
            }
        }
    }

    #[test]
    fn two_aliases_with_different_proxy_or_identity_settings_stay_apart() {
        let plain = canon(&dump("me", "box", 22, ""), Some("box.example.net")).unwrap();
        let proxied = canon(
            &dump("me", "box", 22, "proxyjump bastion.example.net\n"),
            Some("box.example.net"),
        )
        .unwrap();
        let other_key = canon(
            &dump("me", "box", 22, "identityfile /keys/other\n"),
            Some("box.example.net"),
        )
        .unwrap();
        let aliased = canon(
            &dump("me", "box", 22, "hostkeyalias elsewhere\n"),
            Some("box.example.net"),
        )
        .unwrap();
        let slugs = [
            plain.host_slug(),
            proxied.host_slug(),
            other_key.host_slug(),
            aliased.host_slug(),
        ];
        for i in 0..slugs.len() {
            for j in i + 1..slugs.len() {
                assert_ne!(slugs[i], slugs[j], "settings {i} and {j} must stay apart");
            }
        }
    }

    #[test]
    fn unrelated_ssh_settings_do_not_split() {
        let a = canon(&dump("me", "box", 22, "compression no\n"), Some("box.example.net"));
        let b = canon(&dump("me", "box", 22, "compression yes\n"), Some("box.example.net"));
        assert_eq!(a, b);
    }

    #[test]
    fn no_answer_from_any_step_means_no_identity() {
        // The resolver gave nothing.
        assert_eq!(canon(&dump("me", "box", 22, ""), None), None);
        assert_eq!(canon(&dump("me", "box", 22, ""), Some(" . ")), None);
        // ssh -G gave nothing usable: no user, no host name.
        assert_eq!(canon("", Some("box.example.net")), None);
        assert_eq!(canon("user me\nport 22\n", Some("box.example.net")), None);
        assert_eq!(canon("hostname box\nport 22\n", Some("box.example.net")), None);
    }

    #[test]
    fn the_host_slug_is_a_safe_single_path_component_and_shows_a_non_default_port() {
        let c = canon(&dump("me", "box", 2222, ""), Some("box.example.net")).unwrap();
        assert!(c.host_slug().starts_with("box.example.net-p2222-"));
        assert_eq!(c.display(), "me@box.example.net:2222");
        let d = canon(&dump("me", "box", 22, ""), Some("box.example.net")).unwrap();
        assert_eq!(d.display(), "me@box.example.net");
        assert!(!d.host_slug().contains("-p22"));
    }

    #[test]
    fn a_lookup_that_never_answers_gives_up_within_the_bound() {
        // A resolver stand-in is not injectable into the real thread path,
        // so pin the bound on the part that is: ssh_g with a dest that makes
        // a slow-failing ssh, or no ssh at all, must return None promptly.
        let start = std::time::Instant::now();
        let r = ssh_g(
            "no-such-host.invalid",
            Some(std::path::Path::new("/nonexistent/ssh_config")),
            Duration::from_millis(500),
        );
        assert!(r.is_none(), "an unreadable config must not give an answer");
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    /// Two spellings of localhost through an ssh config in a temporary file:
    /// one identity (needs `ssh` on PATH; skipped without it).
    #[test]
    fn two_spellings_of_localhost_through_an_ssh_config_give_one_identity() {
        if Command::new("ssh").arg("-V").output().is_err() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("posh-endpoint-name-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("ssh_config");
        std::fs::write(
            &cfg,
            "Host short\n  HostName localhost\n  User me\nHost long\n  HostName localhost\n  User me\n\
             Host viaproxy\n  HostName localhost\n  User me\n  ProxyJump nowhere.invalid\n",
        )
        .unwrap();
        let short = lookup("short", Some(&cfg));
        let long = lookup("long", Some(&cfg));
        let proxied = lookup("viaproxy", Some(&cfg));
        let _ = std::fs::remove_dir_all(&dir);
        let (Some(short), Some(long), Some(proxied)) = (short, long, proxied) else {
            // No resolver answer for localhost in this sandbox: the rule is
            // then "split", which the other tests pin.
            return;
        };
        assert_eq!(short, long, "two aliases of one machine share one identity");
        assert_ne!(short.host_slug(), proxied.host_slug(), "a proxy splits");
    }
}
