# posh's copy of snow

This is `snow`, the Rust implementation of the Noise Protocol Framework, as
released on crates.io, with one change of posh's own: a P-384 Diffie-Hellman
function. The operator ruled for it on posh#281 (r-d86bbf, 2026-12-29): "posh
keeps its own small copy of the Rust library, because that library lacks
P-384." The design is posh's FDR 0026 (`docs/features/0026-start-without-ssh.md`).
The work is posh#286, and posh#287 watches upstream so the copy can be dropped.

- **Upstream:** https://github.com/mcginty/snow, licence Apache-2.0 OR MIT
  (`LICENSE-APACHE`, `LICENSE-MIT`, kept unchanged).
- **Version and source:** in `UPSTREAM`, with the sha256 of the released
  `.crate` file, checked against crates.io's index when it was fetched.
- **Not offered upstream.** The operator said so (2026-12-29).

## posh's change

One commit on top of the unchanged release ("third_party/snow: add a P-384
DH"). `git log -- third_party/snow` shows the two; `git diff <release
commit> <change commit> -- third_party/snow` is the whole change.

- `DHChoice::P384`, parsed from the name `P384`, behind the cargo feature
  `use-p384` (the optional dependency `p384` 0.14, `ecdh`).
- The `P384` DH in `src/resolvers/default.rs`: keys and DH output are the
  x-coordinate only, 48 bytes (RFC 6090), as the Noise project's working
  document "MLKEM for Noise" names P384
  (https://github.com/noiseprotocol/noise_update/blob/main/NoiseMLKEM.md),
  and as snow's main branch (not yet released) does for P-521. A key of the
  wrong length, at or above the field prime, or off the curve ends the
  handshake with `Error::Dh`.
- `src/handshakestate.rs`, one line: `HandshakeState::dh` passes the remote
  key as `&key[..dh.pub_len()]`, not the whole `MAXDHLEN` buffer. snow's main
  branch has the same line since its P-521 support; without it a DH whose
  keys are shorter than `MAXDHLEN` and that checks the length (P384) fails.
- `src/lib.rs` and `resolve_dh`: P-256 or P-384 alone is a valid DH
  selection, and without `use-curve25519` the name `25519` resolves to
  nothing, so posh builds with no X25519 code in it.
- Tests: RFC 5903 §8.2's published vector, invalid keys, generated keys
  (in `src/resolvers/default.rs`), and `tests/p384.rs`: a whole
  `Noise_IK_P384_AESGCM_SHA512` handshake through the public API, and
  invalid keys refused in msg1 and on the initiator.
- `Cargo.toml` (the file cargo reads) and `Cargo.toml.orig` both carry the
  feature and the dependency.

Nothing else of the release changes: no reformatting (conformist leaves
`third_party/` alone), no change to upstream's tests.

## Taking a new upstream release

1. Commit everything first.
2. `just update-snow VERSION` replaces this directory with the release,
   checked against crates.io's checksum, and keeps this file.
3. Commit that alone ("third_party/snow: snow VERSION as released,
   unchanged"), so that upstream's change reads by itself.
4. Put posh's change back on top: `git cherry-pick` the previous change
   commit, or redo it by hand if it does not apply. Commit it alone.
5. Read what upstream changed between the two releases, above all in
   `src/resolvers/`, `src/handshakestate.rs` and `src/params/`, and run the
   gate (`cargo test --workspace` runs this crate's tests too).
6. If the release brings P-384 of its own, compare its encoding with ours
   and see posh#287: the copy may no longer be needed.
