//! Roaming remote terminal over encrypted UDP (mosh port, simplified state
//! sync: frames are complete dump_vt screen states, optionally diffed).

pub mod agent;
pub mod agent_status;
pub mod channel;
/// Re-export shim: the RFC 0001 capability table moved to posh-proto (github
/// #75) so poshterity can share it; existing `crate::remote::caps::…` paths
/// keep resolving through here.
pub mod caps {
    pub use posh_proto::caps::*;
}
pub mod client;
/// The `crap-present` connect-progress indicator (#1): locate/spawn/teardown of
/// the CRAP viewport child that draws the "establishing connection" spinner on
/// the primary screen while an attach establishes, before the terminal takeover.
pub mod connect_progress;
pub mod crypto;
pub mod datagram;
pub mod diag;
/// The canonical identity of an ssh destination, for the mux endpoint key
/// (posh#293).
pub(crate) mod endpoint_name;
/// Local TCP port forwarding (FDR 0023): the `-L` grammar, the RFC 0017
/// `forward` channel payload and stream engine, and the TCP socket pump the
/// mux daemon and its remote peer splice into their loops.
pub mod forward;
/// Re-export shim: the `Snapshot` model and `new_frame` renderer moved to
/// posh-proto (github #75). `open`/`close` stay here because they inject this
/// crate's terminfo smcup/rmcup pair into posh-proto's param-based
/// `open_with`/`close_with`.
pub mod display {
    pub use posh_proto::display::*;

    /// Takes over the outer terminal on startup (mosh Display::open's smcup),
    /// injecting the terminfo ca_mode bracket for `$TERM`.
    pub fn open() -> Vec<u8> {
        posh_proto::display::open_with(&crate::terminfo::ca_mode_bracket())
    }

    /// Restores the outer terminal on exit (mosh Display::close's rmcup).
    pub fn close() -> Vec<u8> {
        posh_proto::display::close_with(&crate::terminfo::ca_mode_bracket())
    }
}
/// Re-export shim: the swappable frame-sync codecs (DumpDiff/MorphDelta) and
/// their FrameEncoder/FrameApplier traits moved to posh-proto (github #75).
pub mod framesync {
    pub use posh_proto::framesync::*;
}
pub mod history;
pub mod hostmetrics;
/// Re-export shim: the RFC 0014 client-introspection struct, its
/// `CLIENT_IDENT`/`CLIENT_STATE` codecs, and the §4.2 status-line renderer
/// live in posh-proto so the daemon, relay, and client render one struct.
pub mod introspect {
    pub use posh_proto::introspect::*;
}
/// Kitty keyboard control-key matching shared by both clients (posh#130/#131):
/// the `match_kitty_seqs` primitive, the palette-key CSI-u sequence set, and the
/// roaming client's `PaletteKeyNormalizer`.
pub mod kittykeys;
/// The per-destination local mux endpoint (M1, agent-only): destination keys,
/// the hardened `<base>/mux/` socket dir, and the client id
/// (docs/plans/2026-07-28-connection-mux-endpoint-design.md).
pub mod mux;
/// `posh mux ls` as a mesa table: the endpoints this host dials and the
/// peers it serves, parsed from the daemons' status one-liners.
pub mod mux_ls;
/// The command-palette overlay renderer subprocess driver (RFC 0005) and the
/// `composite_palette` compositor. Shared by both this crate's roaming client
/// (`remote::client`) and the local session frame client (`session::client`) so
/// the palette hosts and overlays identically over a roaming and a local
/// session (FDR 0011 Phase 2.3).
pub mod palette;
/// The FDR 0016 session stack's presentation for the palette renderer: the
/// only module that turns a `picker::StackView` into a heading or a row
/// (design 2026-09-21 §3). Shared by both clients like `palette`.
pub mod palette_view;
/// The loaded-mux measurement harness (posh#143/#144, RFC 0011 §9.2/§9.3):
/// real transport through an in-process impairment relay, `#[ignore]`d
/// scenarios run via `just debug-mux-load`.
#[cfg(test)]
mod loadprobe;
#[cfg(test)]
mod perf_probe;
pub mod predict;
/// Thin frame relay (RFC 0008 §3 / FDR 0012 Phase 3): a frame-capable client of
/// the session daemon's socket that forwards the daemon's `ServerFrame` stream
/// to a remote roaming client over the AEAD-UDP transport, owning no terminal
/// model of its own (the single-model collapse).
pub mod relay;
/// `SessionResume`: the aggregate of every offset that must stay continuous when
/// a session's transport is rebuilt under a live viewport (mux-wire reconnect,
/// posh#162; FDR 0012 re-home, posh#186). The reattach path constructs each
/// durable stream from this cursor, and the OPEN wire codec carries it, so a new
/// durable stream is a field the compiler forces every site to handle.
pub mod resume;
/// Shared scrollback scroll-view machinery (FDR 0005): the wheel-intercept
/// `MouseFilter`, the scroll-offset math, and the frozen-history compose. Used
/// by both this crate's roaming client (`remote::client`) and the local session
/// frame client (`session::client`) so the two share one implementation.
pub mod scrollview;
pub mod server;
pub mod sshwrap;
pub mod stats;
pub mod sync;
