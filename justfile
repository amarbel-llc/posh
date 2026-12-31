# posh justfile — eng conventions: verb-noun leaves under bare aggregates,
# aggregates-only `default` (first recipe), eng-nix(7) flags on every nix
# invocation (--show-trace always; -L on builds; --no-link on verify-only).
# See eng-design_patterns-justfile(7) and eng-nix(7).

default: validate lint build test

# --- pre-build -------------------------------------------------------------

validate: validate-devshell

# build-check the devShell (catches devShell-only breakage prod build masks)
[group("pre-build")]
validate-devshell:
    #!/usr/bin/env bash
    set -euo pipefail
    # --no-link: build-check only, no kept artifact.
    system=$(nix eval --raw --impure --expr 'builtins.currentSystem')
    nix build --no-link --show-trace ".#devShells.${system}.default"

lint: lint-fmt lint-doc lint-impure

# Read-only formatting + eng-convention gate (fails if conformist would change
# anything, or an eng linter finds a violation).
#
# run the read-only formatting + eng-convention gate
[group("pre-build")]
lint-fmt:
    #!/usr/bin/env bash
    set -euo pipefail
    # Builds the checks.formatting derivation, which runs `conformist check`
    # against a /nix/store snapshot. Does NOT modify the worktree — the
    # modifying counterpart is `codemod-fmt-conformist`. They share
    # ./conformist.nix, the single config source (the store-pinned git hooks
    # eval it too — there is no committed conformist.toml).
    system=$(nix eval --raw --impure --expr 'builtins.currentSystem')
    nix build ".#checks.${system}.formatting" --no-link --print-build-logs

# Compile every doc/*.scd man page, failing on any scdoc parse error
# (the nested-inline-formatting / leading-bracket pitfalls). Cheap
# dev-loop check so a broken page is caught before the .#posh build's
# postInstall does. Runs scdoc through `nix develop` so it works
# whether or not the devShell is already active (the pre-merge hook
# runs `just` outside it). See eng-manpages(7).
#
# compile every doc/*.scd man page and fail on any scdoc parse error
[group("pre-build")]
lint-doc:
    #!/usr/bin/env bash
    set -euo pipefail
    cd '{{ justfile_directory() }}'
    nix develop --command bash -c '
      fail=0
      for f in doc/*.scd; do
        if scdoc < "$f" > /dev/null; then
          echo "ok   $f"
        else
          echo "FAIL $f"
          fail=1
        fi
      done
      exit "$fail"
    '

lint-impure: lint-worktree

# Impure eng checks against the WORKING TREE (not the sandbox): the eng-impure
# preset's git-state linters — agents-md (CLAUDE.md -> AGENTS.md), git-remotes
# (SSH-only), git-default-branch (master, no main), and sweatfile (`spinclass
# validate`). These need a live .git + profile tools, so they can't run in the
# sandboxed checks.formatting / `lint-fmt`. Builds the impure config in
# /nix/store, then runs `conformist check` rooted at the worktree. See
# conformist-nix(7) and the eng-impure preset.
#
# run the impure eng convention checks against the working tree
[group("pre-build")]
lint-worktree:
    #!/usr/bin/env bash
    set -euo pipefail
    cd '{{ justfile_directory() }}'
    system=$(nix eval --raw --impure --expr 'builtins.currentSystem')
    cfg=$(nix build --no-link --print-out-paths ".#packages.${system}.conformist-impure-config")
    conformist check --config-file "$cfg" --tree-root .

# --- build -----------------------------------------------------------------

build: build-rust build-go build-palette build-toolset

# hermetic Rust workspace build (cargo test --workspace in checkPhase)
[group("build")]
build-rust:
    # The Rust CI gate (github #33); result-posh holds bin/posh, the
    # bin/posh-server alias, and bin/poshterity.
    nix build -L --show-trace ".#posh" -o result-posh

# hermetic posht build (Go/Bubble Tea terminal-capability test)
[group("build")]
build-go:
    # The static posht binary (docs/posht.md). Sources posht/ only, so
    # non-posht changes don't rebuild it.
    nix build -L --show-trace ".#posht" -o result-posht

# hermetic posh-palette build (the command-palette renderer, RFC 0005)
[group("build")]
build-palette:
    # The static posh-palette binary. Sources posh-palette/ only; buildGoModule's
    # checkPhase runs `go test ./...` (version + protocol tests). Also realized
    # by build-toolset via poshToolset; this is the focused dev-loop signal.
    nix build -L --show-trace ".#posh-palette" -o result-posh-palette

# The default output: the full posh toolset (github #73). ./result
# aggregates posh + posh-server + poshterity + posht + posh-palette so a bare
# `nix build` yields the whole set. Also realizes the standalone .#poshterity
# output (`nix run .#poshterity`) so the merge gate exercises it. Cheap once
# build-rust/build-go realized the inputs.
#
# build the full posh toolset into ./result
[group("build")]
build-toolset:
    nix build -L --show-trace -o result
    nix build -L --show-trace --no-link ".#poshterity"


# --- post-build ------------------------------------------------------------

test: test-rust test-go

# run the hermetic Rust test signal (the .#posh checkPhase)
[group("post-build")]
test-rust:
    # Cheap once build-rust has realized the derivation. github #33.
    nix build -L --show-trace --no-link ".#posh"

# hermetic posht build signal (cheap once build-go has realized it)
[group("post-build")]
test-go:
    nix build -L --show-trace --no-link ".#posht"


# --- operational -----------------------------------------------------------

# run the default posh toolset via the flake (nix run . -- <args>)
run-nix *ARGS:
    nix run . -- {{ ARGS }}

# Build and run posht: locally with no arguments, or on <host> (cross-
# compile + scp + run via `posh ssh` — the posh#3 plain-SSH path) when a
# host is given. Extra args go to posht; for local args pass an empty
# host: `just run-posht '' --list`.
#
# build and run posht locally, or on <host>
[group("operational")]
run-posht host="" *ARGS:
    #!/usr/bin/env bash
    set -euo pipefail
    cd '{{ justfile_directory() }}'
    if [ -n '{{ host }}' ]; then
      exec nix shell nixpkgs#go --command posht/run-remote.sh '{{ host }}' {{ ARGS }}
    fi
    nix shell nixpkgs#go --command bash -c 'cd posht && go build -o posht .'
    exec posht/posht {{ ARGS }}

# Cross-compile + scp + run posht inside a PERSISTENT roaming session on
# <host> (`posh host:SESSION`, RFC 0001 §2). This is the path that carries
# the per-frame DECSET 1007 sync, so it reproduces the wheel→arrows bug
# (posh#3/#28) that the plain-ssh `run-posht` path does not. SESSION
# defaults to "posht". To run only the relevant test:
#   just run-posht-session box -- --only altscroll,mouse
#
# run posht inside a persistent roaming session on <host>
[group("operational")]
run-posht-session host session="posht" *ARGS:
    #!/usr/bin/env bash
    set -euo pipefail
    cd '{{ justfile_directory() }}'
    exec nix shell nixpkgs#go --command \
      posht/run-remote.sh --via 'session={{ session }}' '{{ host }}' {{ ARGS }}

# --- codemod ---------------------------------------------------------------

codemod-fmt: codemod-fmt-conformist

# rewrite the worktree in place via conformist (nixfmt + shfmt)
[group("codemod")]
codemod-fmt-conformist:
    # Read-only counterpart is `lint-fmt`. They share ./conformist.nix.
    nix fmt

# --- maintenance -----------------------------------------------------------

clean: clean-build

# remove nix build symlinks (result, result-*) from the worktree
[group("maintenance")]
clean-build:
    rm -rf result result-*

# update every flake input to its latest revision (rewrites flake.lock)
[group("maintenance")]
update-nix:
    nix flake update

# Replace third_party/snow with the released source of the Rust Noise library
# `snow` at VERSION, unchanged, as crates.io serves it (posh#286, ruling
# r-d86bbf: posh keeps its own small copy, with P-384 added). The download is
# checked against the checksum crates.io's index publishes for that version,
# and the version and checksum are written to third_party/snow/UPSTREAM.
#
# Taking a new upstream release (third_party/snow/POSH.md says it in full):
# run this with the new version and commit the result alone, so the upstream
# change can be read by itself; then put posh's own commit (P-384) back on
# top, run the crate's tests, and read what upstream changed before adopting.
# It overwrites third_party/snow, posh's change included: commit first.
#
# fetch a snow release from crates.io into third_party/snow, checksum-verified
[group("maintenance")]
update-snow version="0.10.3":
    #!/usr/bin/env bash
    set -euo pipefail
    cd '{{ justfile_directory() }}'
    v='{{ version }}'
    T="$(mktemp -d)"
    trap 'rm -rf "$T"' EXIT
    curl -fsSL "https://index.crates.io/sn/ow/snow" >"$T/index"
    want="$(jq -r --arg v "$v" 'select(.vers == $v) | .cksum' "$T/index")"
    if [ -z "$want" ]; then
      echo "update-snow: crates.io's index has no snow $v" >&2
      exit 1
    fi
    curl -fsSL "https://static.crates.io/crates/snow/snow-$v.crate" >"$T/snow.crate"
    got="$(sha256sum "$T/snow.crate" | cut -d' ' -f1)"
    if [ "$got" != "$want" ]; then
      echo "update-snow: checksum mismatch for snow $v: index $want, download $got" >&2
      exit 1
    fi
    mkdir -p "$T/x"
    tar -xzf "$T/snow.crate" -C "$T/x"
    keep=""
    [ -f third_party/snow/POSH.md ] && keep="$T/POSH.md" && cp third_party/snow/POSH.md "$keep"
    rm -rf third_party/snow
    mkdir -p third_party
    mv "$T/x/snow-$v" third_party/snow
    [ -n "$keep" ] && cp "$keep" third_party/snow/POSH.md
    printf 'crate = "snow"\nversion = "%s"\nsource = "https://static.crates.io/crates/snow/snow-%s.crate"\nsha256 = "%s"\n' \
      "$v" "$v" "$got" >third_party/snow/UPSTREAM
    echo "snow $v sha256 $got -> third_party/snow"

# Register the version.env merge driver in this clone's git config so
# .gitattributes' `merge=keep-higher-semver` resolves. Required once per clone
# (the driver name lives in .git/config, which is not version-controlled and
# is shared across worktrees via $GIT_COMMON_DIR). posh's sweatfile [hooks]
# create also runs this at `sc start`, so a fresh spinclass worktree is wired
# automatically; this recipe is the manual / non-spinclass path. Idempotent.
#
# register the version.env merge driver in this clone's git config
[group("maintenance")]
install-merge-driver:
    #!/usr/bin/env bash
    set -euo pipefail
    cd '{{ justfile_directory() }}'
    git config merge.keep-higher-semver.name 'keep the higher POSH_VERSION (version.env)'
    git config merge.keep-higher-semver.driver 'scripts/version-merge %O %A %B'
    echo "registered merge.keep-higher-semver driver"

# Version bump + tag + release, per eng-versioning(7). version.env
# (POSH_VERSION) is posh's single source of truth, read by flake.nix at
# eval time and flowed into every crate at build time via each crate's
# build.rs (cargo:rustc-env=POSH_VERSION). `bump-version` is a pure
# mutation; `tag` reads the current value and pushes a signed tag;
# `release` orchestrates changelog -> bump -> commit -> tag -> forge release.
# (mosh and posht keep their own version lineages and are untouched by
# these recipes.)

# Rewrite POSH_VERSION in version.env — the only place the version lives.
# The crates' Cargo.toml package.version is an inert "0.0.0" placeholder
# (version.workspace = true) that build.rs overrides at compile time, so
# there is no Cargo.toml or Cargo.lock version to resync here. Touches no
# other file — committing is `release`'s job. Usage: just bump-version 0.1.1
#
# rewrite POSH_VERSION in version.env
[group("maintenance")]
bump-version new_version:
    #!/usr/bin/env bash
    set -euo pipefail
    cd '{{ justfile_directory() }}'
    sed -E -i 's/^(export POSH_VERSION)=.*/\1={{ new_version }}/' version.env

# Sign + push the tag named after version.env (the "v" prefix is added for
# you), then verify the signature. `message` is declared with a leading `$`
# so just exports it into the environment instead of {{ }}-splicing it into
# the script — a changelog body with backticks or $(...) would otherwise be
# re-parsed by bash into the annotation (eng-versioning(7) § tag recipe).
# Usage: just tag "posh v0.1.1"
#
# sign, push, and verify the tag named after version.env
[group("maintenance")]
tag $message:
    #!/usr/bin/env bash
    set -euo pipefail
    cd '{{ justfile_directory() }}'
    . version.env
    tag="v${POSH_VERSION:?missing POSH_VERSION in version.env}"
    git tag -s -m "$message" "$tag"
    gum log --level info "created tag $tag"
    git push origin "$tag"
    gum log --level info "pushed $tag"
    git tag -v "$tag"

# Cut a release from the default branch (eng-versioning(7) § release):
# refuse off master; generate the changelog (commits since the previous v*
# tag) BEFORE bumping so the bump commit isn't in its own changelog; bump
# version.env (the only versioned file — Pattern B, no Cargo.toml resync),
# commit, push the branch (so the bump lands on master, not just the tag),
# sign+push+verify a v<sem> tag, and create the release on posh's Forgejo
# forge with the changelog as the body. The bump+commit is idempotent:
# skipped when version.env already holds <new>. Usage: just release 0.1.1
#
# `smith` is the forge tool here — not `fj` (despite eng-versioning(7)'s
# `fj release create`) and not `gh`. `origin` is the canonical
# code.linenisgreat.com/posh.git, which fronts the forge, and `smith`
# resolves that owner-less URL to the repo by itself, so no --host/--repo;
# `gh` cannot, since it is not a GitHub host. `smith` comes from the user
# profile, not this flake's devShell.
#
# cut a release from master: changelog, bump, tag, forge release
[group("maintenance")]
release new_version:
    #!/usr/bin/env bash
    set -euo pipefail
    cd '{{ justfile_directory() }}'

    # Release only from the default branch.
    branch="$(git rev-parse --abbrev-ref HEAD)"
    if [ "$branch" != "master" ]; then
        gum log --level error "release only allowed from master (on '$branch')"
        exit 1
    fi

    header="posh v{{ new_version }}"
    # Commits since the last v* tag (all history when none exists yet),
    # computed BEFORE the bump so the bump commit isn't in its own changelog.
    last_tag="$(git describe --tags --abbrev=0 --match 'v*' 2>/dev/null || true)"
    if [ -n "$last_tag" ]; then
        changelog="$(git log --no-merges --pretty='- %s' "${last_tag}..HEAD")"
    else
        changelog="$(git log --no-merges --pretty='- %s')"
    fi
    notes="$header"$'\n\n'"${changelog:-- (no changes recorded)}"

    # Idempotent bump: skip when version.env already holds the target, else
    # `git commit` would abort with "nothing to commit".
    . version.env
    if [ "${POSH_VERSION:-}" != "{{ new_version }}" ]; then
        just bump-version "{{ new_version }}"
        git add version.env
        git commit -m "$header"
    else
        gum log --level info "version.env already at {{ new_version }}; skipping bump/commit"
    fi

    # Land the release-bump commit on the branch, not just the tag. `just tag`
    # pushes only the tag; without this, origin/master's version.env never
    # advances, so the bump lives only on the tag commit (which later worktree
    # merges orphan) and `posh version` keeps reporting the pre-bump value. Runs
    # before tagging so a non-fast-forward (origin/master moved) aborts the
    # release instead of cutting a tag off a stale master.
    git push origin "$branch"

    # The full changelog rides as the tag annotation (safe via tag's $message).
    just tag "$notes"
    # Publish against the tag `just tag` just signed and pushed (`--tag` is a
    # PRE-EXISTING tag; smith's `--create-tag` would make an unsigned one).
    smith release create "$header" --tag "v{{ new_version }}" --body "$notes"

# --- debug -----------------------------------------------------------------

# Exercise scripts/version-merge (the version.env semver merge driver) on
# synthetic %O/%A/%B blobs and assert the higher POSH_VERSION wins, in both
# orderings, plus the fail-safe (non-zero exit when a side lacks a parseable
# version). Debug-only; the driver's real exercise is a rebase conflict.
#
# exercise scripts/version-merge on synthetic %O/%A/%B blobs
[group("debug")]
debug-version-merge:
    #!/usr/bin/env bash
    set -euo pipefail
    cd '{{ justfile_directory() }}'
    tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
    fail=0
    assert_eq() { # <label> <expected> <actual>
      if [ "$2" = "$3" ]; then echo "  PASS $1"; else echo "  FAIL $1: expected '$2' got '$3'"; fail=1; fi
    }
    mk() { printf 'export POSH_VERSION=%s\n' "$1"; }

    # theirs higher: ours=0.1.8, theirs=0.2.0 -> 0.2.0 wins, exit 0
    o="$tmp/o" a="$tmp/a" b="$tmp/b"
    mk 0.1.0 >"$o"; mk 0.1.8 >"$a"; mk 0.2.0 >"$b"
    scripts/version-merge "$o" "$a" "$b"; rc=$?
    assert_eq "theirs-higher exit" 0 "$rc"
    assert_eq "theirs-higher value" "export POSH_VERSION=0.2.0" "$(cat "$a")"

    # ours higher: ours=0.3.0, theirs=0.2.5 -> ours kept, exit 0
    mk 0.1.0 >"$o"; mk 0.3.0 >"$a"; mk 0.2.5 >"$b"
    scripts/version-merge "$o" "$a" "$b"; rc=$?
    assert_eq "ours-higher exit" 0 "$rc"
    assert_eq "ours-higher value" "export POSH_VERSION=0.3.0" "$(cat "$a")"

    # double-digit ordering (lexical trap): 0.9.0 vs 0.10.0 -> 0.10.0 wins
    mk 0.1.0 >"$o"; mk 0.9.0 >"$a"; mk 0.10.0 >"$b"
    scripts/version-merge "$o" "$a" "$b"
    assert_eq "semver-not-lexical" "export POSH_VERSION=0.10.0" "$(cat "$a")"

    # fail-safe: theirs unparseable -> non-zero exit, ours untouched
    mk 0.1.0 >"$o"; mk 0.1.8 >"$a"; printf 'garbage\n' >"$b"
    if scripts/version-merge "$o" "$a" "$b" 2>/dev/null; then
      echo "  FAIL fail-safe: expected non-zero exit"; fail=1
    else
      echo "  PASS fail-safe exit"
    fi
    assert_eq "fail-safe untouched" "export POSH_VERSION=0.1.8" "$(cat "$a")"

    [ "$fail" -eq 0 ] && echo "version-merge: all checks passed" || { echo "version-merge: FAILURES"; exit 1; }

# End-to-end proof that git actually invokes the keep-higher-semver driver via
# .gitattributes: build a throwaway repo under .tmp/, wire the driver + a
# `version.env merge=keep-higher-semver` attribute, create a real divergent
# version.env conflict, merge, and assert the higher semver landed with NO
# conflict markers. Exercises the git plumbing the unit test (debug-version-
# merge) cannot. Debug-only.
#
# prove git invokes the keep-higher-semver driver, in a throwaway repo
[group("debug")]
debug-merge-driver-e2e:
    #!/usr/bin/env bash
    set -euo pipefail
    cd '{{ justfile_directory() }}'
    driver="$PWD/scripts/version-merge"
    repo=$(mktemp -d "$PWD/.tmp/merge-e2e.XXXXXX"); trap 'rm -rf "$repo"' EXIT
    cd "$repo"
    git init -q
    git config user.email e2e@posh.test
    git config user.name "posh e2e"
    git config commit.gpgsign false
    git config merge.keep-higher-semver.name "keep higher POSH_VERSION"
    git config merge.keep-higher-semver.driver "$driver %O %A %B"
    printf 'version.env merge=keep-higher-semver\n' >.gitattributes
    printf 'export POSH_VERSION=0.1.0\n' >version.env
    git add -A; git commit -qm base
    # branch bumps to 0.1.8
    git switch -qc feature
    printf 'export POSH_VERSION=0.1.8\n' >version.env
    git commit -qam "feature: bump 0.1.8"
    # master races ahead to 0.2.0 (a release)
    git switch -q master
    printf 'export POSH_VERSION=0.2.0\n' >version.env
    git commit -qam "release: 0.2.0"
    # merge feature into master: without the driver this conflicts on version.env
    git merge -q --no-edit feature
    got=$(cat version.env)
    if grep -q '^<<<<<<<' version.env; then
      echo "FAIL: conflict markers present — driver did not fire"; exit 1
    fi
    if [ "$got" = "export POSH_VERSION=0.2.0" ]; then
      echo "PASS: merge kept higher semver (0.2.0), no conflict markers"
    else
      echo "FAIL: expected 0.2.0, got '$got'"; exit 1
    fi

# Run cargo against the Rust workspace in the devShell — the fast dev-loop
# (incremental, in-worktree). The hermetic gate is build-rust/test-rust.
#
# run cargo against the Rust workspace in the devShell
[group("debug")]
debug-cargo *ARGS:
    nix develop --command cargo {{ ARGS }}

# The posh#276 trial: one command that starts its OWN scratch sessions (never a
# real one; they live under /tmp/posh-hp-*), each with a numbered-line flood
# running, hands each to a second build by way A (exec) and way B (caretaker)
# alternately, and prints one `TRIAL VERDICT: PASS|FAIL` line. NEW and OLD are
# two builds' test binaries (OLD defaults to NEW): build each with `cargo test
# -p posh --bin posh --no-run` and copy the printed executable. It starts
# nothing that asks for a PIN or a touch. Run it only on the operator's word;
# it is a few seconds of light load per session, no more.
#
# run the hand-over trial between two builds of the prototype
[group("debug")]
debug-handover-trial new old="" sessions="4":
    #!/usr/bin/env bash
    set -uo pipefail
    old='{{ old }}'
    if [ -z "$old" ]; then old='{{ new }}'; fi
    echo "new build: {{ new }}"
    echo "old build: $old"
    echo "host: $(hostname)  load: $(cut -d' ' -f1-3 /proc/loadavg)  mem available kB: $(awk '/MemAvailable/{print $2}' /proc/meminfo)"
    POSH_HP_OLD_BIN="$old" POSH_HP_TRIAL_SESSIONS='{{ sessions }}' \
      '{{ new }}' --exact session::daemon::handover::tests::trial --ignored --nocapture --test-threads=1 2>&1 \
      | grep -E -A12 'TRIAL|panicked|^---'
    exit "${PIPESTATUS[0]}"

# Drive the `real_binary_*` palette round-trips (RFC 0005 views, FDR 0016
# picker) against a FRESHLY BUILT posh-palette instead of whatever is on
# PATH — the profile's renderer may predate the tree's protocol surface, in
# which case those tests skip. The agent dev-loop for renderer changes.
#
# run the palette round-trip tests against a fresh posh-palette build
[group("debug")]
debug-palette-e2e: build-palette
    POSH_PALETTE="{{ justfile_directory() }}/result-posh-palette/bin/posh-palette" \
      nix develop --command cargo test -p posh -- real_binary

# Smoke the FDR 0016 top-level picker headlessly: run the worktree's `ph`
# (a symlink to the debug posh, so argv[0] routes the front-door) with the
# fresh renderer in a detached tmux pane against THIS host's real sessions,
# print the drawn picker, dismiss it with Esc, and print what it left
# behind. Reads only (`posh list` probes); nothing is attached.
#
# smoke the top-level `ph` picker in a detached tmux pane
[group("debug")]
debug-ph-picker-smoke: build-palette
    #!/usr/bin/env bash
    set -euo pipefail
    dir="{{ justfile_directory() }}/.tmp/phpick"
    mkdir -p "$dir"
    nix develop --command cargo build -p posh
    ln -sfn "{{ justfile_directory() }}/target/debug/posh" "$dir/ph"
    tmux kill-session -t posh-phpick 2>/dev/null || true
    tmux new-session -d -s posh-phpick -x 100 -y 30 \
      "env POSH_PALETTE='{{ justfile_directory() }}/result-posh-palette/bin/posh-palette' \
        '$dir/ph' 2>'$dir/stderr.log'; echo \"ph exited: \$?\"; sleep 30"
    sleep 4
    echo "== picker (before Esc) =="
    tmux capture-pane -p -t posh-phpick
    tmux send-keys -t posh-phpick Escape
    sleep 1
    echo "== after Esc =="
    tmux capture-pane -p -t posh-phpick
    echo "== stderr =="
    cat "$dir/stderr.log" || true
    tmux kill-session -t posh-phpick 2>/dev/null || true

# PROTOTYPE app-presented modal demo (docs/plans/2026-10-24-app-modals-for-restart.md):
# in a throwaway POSH_DIR, start a session `demo` (an "agent" printing a line a
# second), attach a viewer to it in a detached tmux pane with the FRESH
# renderer, raise a countdown with `posh modal demo`, and capture the pane at
# each step. SCENARIO picks the walk (secs = the countdown length):
#   cancel    banner, Ctrl-^ opens the countdown, Enter on "Cancel restart"
#             (focus starts on the safest button): modal exits 10 (cancelled)
#   esc       Ctrl-^ then Esc: on_dismiss=cancel, so Esc cancels: exits 10
#   hide      like esc but --on-dismiss hide: Esc only hides the view, the
#             banner stays and the daemon's clock times out: exits 0 (proceed)
#   timeout   nobody answers: the daemon's clock ends it: exits 0 (proceed)
#   probe     `posh modal --probe` before and after the viewer leaves
#   noviewer  no viewer attached: exits 0 at once, outcome no-viewer
#   manual    set the session up and PRINT the two commands to try it
#             yourself in a real terminal (no tmux, no cleanup)
# Exit codes: 0 proceed, 10 cancelled, 11 busy, 12 invalid. What this cannot
# judge is the look and feel: that is the operator's call.
#
# raise a restart countdown on a throwaway session and capture what a viewer sees
[group("debug")]
debug-modal-demo scenario="cancel" secs="30": build-palette
    #!/usr/bin/env bash
    set -uo pipefail
    root="{{ justfile_directory() }}"
    dir="$root/.tmp/modaldemo"
    sock="$dir/posh"
    case "$sock" in "$root"/.tmp/*/posh) : ;; *) echo "refusing: POSH_DIR '$sock' not under .tmp"; exit 1 ;; esac
    tmux -L posh-modaldemo kill-server 2>/dev/null || true
    rm -rf "$dir"; mkdir -p "$sock"; chmod 700 "$dir" "$sock"
    nix develop --command cargo build -p posh || exit 1
    P="$root/target/debug/posh"
    pal="$root/result-posh-palette/bin/posh-palette"
    export POSH_DIR="$sock" POSH_GROUP=default POSH_PALETTE="$pal" POSH_APP_MODAL=1
    unset POSH_SESSION
    "$P" attach --detach demo -- sh -c 'while :; do echo "agent working $(date +%T)"; sleep 1; done' >/dev/null
    TM=(tmux -L posh-modaldemo)
    cap() { echo "== $1 =="; "${TM[@]}" capture-pane -p -t s 2>/dev/null; echo; }
    key() { "${TM[@]}" send-keys -t s "$@"; }
    attach() {
      "${TM[@]}" new-session -d -s s -x 100 -y 20 \
        "env POSH_DIR='$sock' POSH_GROUP=default POSH_PALETTE='$pal' POSH_APP_MODAL=1 '$P' attach demo; echo VIEWER_EXITED_\$?; sleep 120"
      sleep 2
    }
    finish() { "$P" kill demo >/dev/null 2>&1; "${TM[@]}" kill-server 2>/dev/null; }
    case "{{ scenario }}" in
      manual)
        echo "session ready. In one terminal:"
        echo "  env POSH_DIR='$sock' POSH_GROUP=default POSH_PALETTE='$pal' POSH_APP_MODAL=1 '$P' attach demo"
        echo "then in another:"
        echo "  env POSH_DIR='$sock' POSH_GROUP=default '$P' modal demo --timeout {{ secs }}; echo exit=\$?"
        echo "(Ctrl-^ in the viewer reviews the countdown; clean up: POSH_DIR='$sock' POSH_GROUP=default '$P' kill demo)"
        exit 0 ;;
      try)
        # Self-test of debug-modal-try: run it in a tmux pane (a real tty), wait
        # for the banner, then press Ctrl-^ and Enter like a user would.
        "${TM[@]}" new-session -d -s s -x 100 -y 24 -c "$root" \
          "just debug-modal-try {{ secs }} cancel; echo TRY_EXITED_\$?; sleep 120"
        for _ in $(seq 1 90); do
          "${TM[@]}" capture-pane -p -t s 2>/dev/null | grep -q 'left - Ctrl-^' && break; sleep 1
        done
        cap "debug-modal-try in a pane (expect the banner on row 1)"
        key C-^; sleep 1
        cap "after Ctrl-^ (expect the countdown view)"
        key Enter; sleep 4
        cap "after Enter on Cancel restart (expect the banner gone and the recipe's report)"
        finish; exit 0 ;;
      noviewer)
        echo "== no viewer attached =="
        t0=$(date +%s); "$P" modal demo --timeout {{ secs }}; echo "exit=$? after $(( $(date +%s) - t0 ))s"
        finish; exit 0 ;;
      probe)
        echo "== probe, no viewer =="; "$P" modal --probe demo; echo "exit=$?"
        attach
        echo "== probe, one viewer attached =="; "$P" modal --probe demo; echo "exit=$?"
        finish; exit 0 ;;
    esac
    attach
    cap "the session before the countdown"
    flags=""
    [ "{{ scenario }}" = hide ] && flags="--on-dismiss hide"
    "$P" modal demo --timeout {{ secs }} --title "Restarting agent" $flags >"$dir/modal.out" 2>&1 &
    mp=$!
    sleep 2
    cap "banner only (expect a reverse-video bar on row 1 with the seconds left)"
    case "{{ scenario }}" in
      cancel)
        key C-^; sleep 1
        cap "after Ctrl-^ (expect the countdown view: time, bar, [Cancel restart] [Restart now])"
        key Enter; sleep 1
        cap "after Enter on Cancel restart (expect the banner and view gone)" ;;
      esc)
        key C-^; sleep 1
        cap "after Ctrl-^"
        key Escape; sleep 1
        cap "after Esc (on_dismiss=cancel: expect the banner gone)" ;;
      hide)
        key C-^; sleep 1
        cap "after Ctrl-^"
        key Escape; sleep 2
        cap "after Esc with --on-dismiss hide (expect the view gone, the banner STILL counting)" ;;
      timeout)
        sleep $(( {{ secs }} + 2 ))
        cap "after the daemon's clock ran out (expect the banner gone)" ;;
    esac
    wait $mp; code=$?
    echo "== posh modal output =="; cat "$dir/modal.out"; echo "== exit code: $code =="
    echo "== daemon log (modal lines) =="; grep -h modal "$sock"/default/demo.log 2>/dev/null || true
    finish

# PROTOTYPE app-presented modal, INTERACTIVE: run this in the terminal you want
# to test. It starts a throwaway session `demo` (an "agent" printing a line a
# second), schedules `posh modal` (SECS long) to fire 3 seconds after the setup,
# and attaches YOUR terminal to the session in the foreground. Then try it:
#   - the bar on row 1 counts down (the first output line is hidden under it)
#   - Ctrl-^ (Ctrl-Shift-6 on a US keyboard) opens the countdown view
#   - Left/Right move focus, Enter chooses, Esc takes the request's on_dismiss
#     (cancel by default; `dismiss=hide` makes Esc only hide the view)
#   - Ctrl-\ detaches (the modal then ends with no viewer and the restart proceeds)
# When the attach ends it prints what `posh modal` returned (exit 10 = you
# cancelled, 0 = it proceeded) and kills the throwaway session. Needs a tty (it
# refuses without one); the scripted equivalents are debug-modal-demo and
# debug-modal-record.
#
# try the restart countdown by hand in this terminal
[group("debug")]
debug-modal-try secs="30" dismiss="cancel": build-palette
    #!/usr/bin/env bash
    set -uo pipefail
    [ -t 0 ] && [ -t 1 ] || { echo "debug-modal-try needs an interactive terminal (stdin and stdout must be ttys)"; exit 1; }
    root="{{ justfile_directory() }}"
    dir="$root/.tmp/modaltry"
    sock="$dir/posh"
    case "$sock" in "$root"/.tmp/*/posh) : ;; *) echo "refusing: POSH_DIR '$sock' not under .tmp"; exit 1 ;; esac
    rm -rf "$dir"; mkdir -p "$sock"; chmod 700 "$dir" "$sock"
    nix develop --command cargo build -p posh || exit 1
    P="$root/target/debug/posh"
    export POSH_DIR="$sock" POSH_GROUP=default POSH_PALETTE="$root/result-posh-palette/bin/posh-palette" POSH_APP_MODAL=1
    unset POSH_SESSION
    "$P" attach --detach demo -- sh -c 'while :; do echo "agent working $(date +%T)"; sleep 1; done' >/dev/null
    ( sleep 3
      "$P" modal demo --timeout {{ secs }} --title "Restarting agent" --on-dismiss {{ dismiss }} >"$dir/modal.out" 2>&1
      echo $? >"$dir/modal.code" ) &
    bg=$!
    "$P" attach demo
    # The attach ended (detach, or the modal's session was killed): report.
    sleep 1; kill $bg 2>/dev/null; wait $bg 2>/dev/null
    echo "== posh modal returned =="; cat "$dir/modal.out" 2>/dev/null || echo "(not raised: you left before it fired)"
    echo "== exit code: $(cat "$dir/modal.code" 2>/dev/null || echo n/a) (10 = cancelled, 0 = proceeded) =="
    "$P" kill demo >/dev/null 2>&1

# PROTOTYPE app-presented modal, RECORDED with poshterity instead of tmux: the
# viewer (`posh attach demo`) runs under `poshterity record` on a fixed 80x24
# PTY, an expect-style `--script` types the keys once the viewer's live screen
# shows what each one reacts to, and the checks replay the .castx through
# posh-term with `poshterity seek` (no terminal, no sleeps anywhere in it).
# SCENARIO as in debug-modal-demo (cancel, esc, hide, timeout). It prints PASS /
# FAIL per check and exits non-zero on any FAIL; the .castx stays in
# .tmp/modalrec/ for `poshterity step <file> --by write --dump text`.
# Known shortcomings of this approach are listed in the design note
# (docs/plans/2026-10-24-app-modals-for-restart.md, "poshterity shortcomings").
#
# record a restart countdown viewer with poshterity and assert on the replay
[group("debug")]
debug-modal-record scenario="cancel" secs="30": build-palette
    #!/usr/bin/env bash
    set -uo pipefail
    root="{{ justfile_directory() }}"
    dir="$root/.tmp/modalrec"
    sock="$dir/posh"
    case "$sock" in "$root"/.tmp/*/posh) : ;; *) echo "refusing: POSH_DIR '$sock' not under .tmp"; exit 1 ;; esac
    rm -rf "$dir"; mkdir -p "$sock"; chmod 700 "$dir" "$sock"
    nix develop --command cargo build -p posh -p poshterity || exit 1
    P="$root/target/debug/posh"; PT="$root/target/debug/poshterity"
    export POSH_DIR="$sock" POSH_GROUP=default POSH_PALETTE="$root/result-posh-palette/bin/posh-palette" POSH_APP_MODAL=1
    unset POSH_SESSION
    "$P" attach --detach demo -- sh -c 'while :; do echo "agent working $(date +%T)"; sleep 1; done' >/dev/null
    F="$dir/viewer.castx"
    flags=""; [ "{{ scenario }}" = hide ] && flags="--on-dismiss hide"
    # The driver is an expect-style poshterity script: each key waits for the
    # viewer's LIVE screen to show what it is reacting to (no sleeps). Ctrl-^ is
    # \x1e, Enter \r, Esc \e. It ends when the last wait is satisfied.
    S="$dir/driver.script"
    B='left - Ctrl-^ to review'
    case "{{ scenario }}" in
      cancel)  printf 'wait-for %s\nsend \\x1e\nwait-for Time left\nsend \\r\nwait-lacks Time left\nwait-lacks %s\n' "$B" "$B" >"$S"; want=10 ;;
      esc)     printf 'wait-for %s\nsend \\x1e\nwait-for Time left\nsend \\e\nwait-lacks Time left\nwait-lacks %s\n' "$B" "$B" >"$S"; want=10 ;;
      hide)    printf 'wait-for %s\nsend \\x1e\nwait-for Time left\nsend \\e\nwait-lacks Time left\nwait-lacks --timeout %s %s\n' "$B" $(( {{ secs }} + 5 )) "$B" >"$S"; want=0 ;;
      timeout) printf 'wait-for %s\nwait-lacks --timeout %s %s\n' "$B" $(( {{ secs }} + 5 )) "$B" >"$S"; want=0 ;;
      *) echo "scenario must be cancel|esc|hide|timeout"; exit 64 ;;
    esac
    # --size pins the PTY; --script drives the viewer and ends the recording
    # (hanging the viewer up) when its last step is satisfied.
    "$PT" record --size 80x24 --script "$S" --out "$F" -- "$P" attach demo </dev/null >/dev/null 2>"$dir/record.err" &
    rp=$!
    # Raise the modal once the viewer is attached (it counts as capable), not
    # after a guessed sleep.
    for _ in $(seq 1 40); do
      "$P" modal --probe demo 2>/dev/null | grep -q '"capable":1' && break; sleep 0.25
    done
    "$P" modal demo --timeout {{ secs }} --title "Restarting agent" $flags >"$dir/modal.out" 2>&1
    code=$?
    wait $rp; drv=$?
    "$P" kill demo >/dev/null 2>&1
    echo "modal exit=$code (want $want); recording: $F ($(wc -c <"$F") bytes)"
    # Replay helpers, one `poshterity seek` process each (it replays the
    # recording once, write by write). Conditions: --contains / --lacks / --from-write.
    # screen_where prints the first matching screen; where prints its write index.
    screen_where() { "$PT" seek "$F" "$@" 2>/dev/null; }
    where() { "$PT" seek "$F" "$@" 2>&1 >/dev/null | sed -n 's/^poshterity: write \([0-9]*\) .*/\1/p'; }
    fail=0
    check() { if [ "$2" = ok ]; then echo "PASS  $1"; else echo "FAIL  $1"; fail=1; fi; }
    [ "$code" = "$want" ] && check "modal exit code is $want" ok || check "modal exit code is $want (got $code)" bad
    if [ "$drv" = 0 ]; then check "driver script ran to its end" ok; else check "driver script ran to its end (exit $drv)" bad; cat "$dir/record.err"; fi
    b=$(where --contains "$B")
    [ -n "$b" ] && check "banner appears (write $b)" ok || check "banner appears" bad
    if [ -n "$b" ]; then
      [ "$(screen_where --contains "$B" | head -1 | grep -c 'Restarting agent')" = 1 ] && check "banner is on row 1" ok || check "banner is on row 1" bad
      # the bar is reverse video (a text dump alone cannot say so)
      [ -n "$(where --styled 'Restarting agent=inverse,bold' --contains "$B")" ] && check "banner is a bold reverse-video bar" ok || check "banner is a bold reverse-video bar" bad
    fi
    case "{{ scenario }}" in
      cancel|esc|hide)
        v=$(where --contains 'Time left' --contains 'Cancel restart' --contains 'Restart now')
        [ -n "$v" ] && check "countdown view opens on Ctrl-^ with both buttons (write $v)" ok || check "countdown view opens on Ctrl-^ with both buttons" bad
        if [ -n "$v" ]; then
          # first screen after the view in which it is gone (the session still showing)
          g=$(where --from-write "$v" --lacks 'Time left' --contains 'agent working')
          [ -n "$g" ] && check "view closes (write $g)" ok || check "view closes" bad
          if [ -n "$g" ]; then
            if [ "{{ scenario }}" = hide ]; then
              # the banner must be on THAT very screen: Esc hid only the view
              [ "$(where --from-write "$g" --lacks 'Time left' --contains "$B")" = "$g" ] && check "Esc with on_dismiss=hide leaves the banner counting" ok || check "banner stays after hide" bad
            else
              # The view closes the moment the user chooses; the banner goes with
              # the daemon's `clear`, one round trip later. Find that screen and
              # report how many writes the banner outlived the view.
              c=$(where --from-write "$g" --lacks "$B" --lacks 'Time left' --contains 'agent working')
              [ -n "$c" ] && check "banner gone once the modal is answered (write $c)" ok || check "banner gone once the modal is answered" bad
              [ -n "$c" ] && echo "INFO  banner outlived the closed view by $(( c - g )) write(s) (view closed at write $g)"
            fi
          fi
        fi ;;
      timeout)
        # the banner must be gone from some later screen that still shows the session
        gone=$(where --from-write "${b:-1}" --contains 'agent working' --lacks "$B")
        [ -n "$gone" ] && check "banner gone after the daemon's clock ran out (write $gone)" ok || check "banner gone after timeout" bad ;;
    esac
    echo "-- screen with the countdown view (first match) --"
    [ -n "${v:-}" ] && screen_where --contains 'Time left' --contains 'Cancel restart' --contains 'Restart now'
    exit $fail

# Verify the FDR 0019 interactive establish modal end to end in an isolated tmux
# pane, with NO remote: a stub `ssh` first on PATH plays the bootstrap — it
# answers `ssh -G` (the dial resolver), raises a host-key-style prompt on its
# tty, waits for the typed answer, then runs the remote command LOCALLY
# (`posh-server` beside it is a symlink to the worktree posh), so a real
# roaming server comes up on loopback and the attach proceeds to a live
# session. Captures the pane at each step — the prompt inside the modal on the
# taken-over screen, the live session after the answer (the POSH CONNECT line
# and key must never appear), the restored primary screen after `exit` — then
# prints the stderr the takeover captured and replayed. Isolated like
# debug-ph-stack-repro (throwaway POSH_DIR, a dedicated tmux server). With
# the default `mux=0` the endpoint is gated off so only the foreground path
# runs; `mux=1` exercises the posh#198 seeded path instead — the stub's
# prompt is the ENDPOINT bootstrap's, answered once in the modal, and the
# session then rides the mux channel with no second prompt and no fallback
# warning in the replayed stderr (a lingering mux daemon under the throwaway
# dir exits on its own after its linger). Best-effort; the hermetic signal is
# the connect_progress/sshwrap unit tests.
#
# verify the interactive establish modal against a stub ssh in a tmux pane
[group("debug")]
debug-verify-establish-modal mux="0": build-palette
    #!/usr/bin/env bash
    set -uo pipefail
    root="{{ justfile_directory() }}"
    dir="$root/.tmp/estmodal"
    sock="$dir/posh"
    case "$sock" in "$root"/.tmp/*/posh) : ;; *) echo "refusing: POSH_DIR '$sock' not under .tmp"; exit 1 ;; esac
    rm -rf "$dir"; mkdir -p "$sock" "$dir/bin"; chmod 700 "$dir" "$sock"
    nix develop --command cargo build -p posh
    P="$root/target/debug/posh"
    ln -sfn "$P" "$dir/bin/posh-server"
    ln -sfn "$P" "$dir/ph"
    {
      echo '#!/bin/sh'
      echo '# stub ssh: `-G -- host` answers the dial resolver; otherwise prompt on the'
      echo '# tty like a first connect, then run the remote command locally.'
      echo 'if [ "$1" = "-G" ]; then echo "hostname $3"; exit 0; fi'
      echo 'for last; do :; done'
      echo "printf \"The authenticity of host 'stub' can't be established.\\\\n\""
      echo 'printf "Are you sure you want to continue connecting (yes/no)? "'
      echo 'read -r answer'
      echo "echo \"Warning: Permanently added 'stub' (you answered: \$answer).\" >&2"
      echo 'eval "$last"'
    } >"$dir/bin/ssh"
    chmod +x "$dir/bin/ssh"
    pal="$root/result-posh-palette/bin/posh-palette"
    crap="$(nix develop --command sh -c 'command -v crap-present' 2>/dev/null || true)"
    TM=(tmux -L posh-estmodal)
    "${TM[@]}" kill-server 2>/dev/null || true
    "${TM[@]}" new-session -d -s s -x 100 -y 30 \
      "env -u POSH_SESSION -u POSH_KEY PATH='$dir/bin':\"\$PATH\" POSH_DIR='$sock' POSH_GROUP=default \
        POSH_MUX='{{ mux }}' POSH_MUX_SESSIONS='{{ mux }}' POSH_PALETTE='$pal' POSH_CRAP_PRESENT='$crap' POSH_DEBUG_LOG='$dir/posh.log' \
        '$dir/ph' 127.0.0.1:dev 2>'$dir/stderr.log'; echo PH_EXITED_\$?; sleep 60"
    sleep 3
    cap() { echo "== $1 =="; "${TM[@]}" capture-pane -p -t s 2>/dev/null; echo; }
    key() { "${TM[@]}" send-keys -t s "$@"; }
    cap "modal hosting the stub ssh (expect the yes/no question on the taken-over screen)"
    key -l 'yes'; key Enter; sleep 5
    cap "after answering yes (expect a live session prompt; never POSH CONNECT or a key)"
    key -l 'exit'; key Enter; sleep 3
    cap "after exit (expect the restored primary screen with PH_EXITED_0)"
    echo "== stderr (replayed after rmcup: expect [client exited]; the stub's Warning went to ITS tty, i.e. the modal) =="
    cat "$dir/stderr.log" 2>/dev/null || true
    echo "== posh.log tail =="
    tail -n 15 "$dir/posh.log" 2>/dev/null || true
    "${TM[@]}" kill-server 2>/dev/null || true
    env POSH_DIR="$sock" "$P" kill dev >/dev/null 2>&1 || true

# Time a `ph host:session` connect over an EMULATED poor link, entirely inside
# an unprivileged user+net+pid namespace (`unshare -rn --pid`): the namespace
# has only its own loopback, a netem qdisc on THAT lo adds delay/jitter/loss
# (rtt_ms is the round trip: each direction gets rtt_ms/2; loss_pct applies to
# every packet in each direction), and the whole posh pair runs on 127.0.0.1
# inside it. The host's real interfaces are never touched: the inner script
# refuses to add netem unless `ip -o link` shows lo alone. The pid namespace
# means every daemon the run starts (session daemon, mux endpoint, posh-server)
# dies with it — nothing outlives the recipe, and no outside process is seen.
#
# The ssh leg is NOT reproduced: a stub `ssh` first on PATH answers `ssh -G`
# (the dial resolver) and runs the remote command locally, logging when each
# bootstrap starts and ends. SSH_CONNECTION is unset in the pane: inherited
# from an operator's own ssh login it would make the "remote" posh-server
# report that login's address as POSH IP, unreachable inside the netns. So the numbers are posh's OWN establishment cost
# (endpoint/relay bootstrap process, UDP handshake, session OPEN, first frame)
# on the impaired link, with a real fresh ssh connection's ~7-9 round trips
# (TCP, banner, KEX, auth, channel, exec) to be ADDED per ssh invocation.
# The session shell is a marker script (prints READY_MARK, then sh), so the
# first screen is detected by polling the tmux pane for the marker.
#
# Each run does a COLD attempt (fresh POSH_DIR: no mux endpoint, no session)
# then a WARM one (pane killed, so the client is gone but the endpoint lingers
# and the session survives). mux=1 is the default M2 path (POSH_MUX and
# POSH_MUX_SESSIONS on); mux=0 is the per-invocation relay path. Output per
# attempt: total ms to the first screen, then every ssh-stub and debug-log line
# re-stamped as +ms from the attempt start (the mux daemon's own log included),
# then the captured stderr (mux fallback warnings land there). Exit 2 means
# netem/namespaces are unavailable here. Not a hermetic test; a measurement aid
# for docs/plans/2026-11-04-slow-connect-poor-links.md.
#
# time ph host:session establishment over a netem-impaired loopback in a private netns
[group("debug")]
debug-netem-connect rtt_ms="0" loss_pct="0" mux="1" runs="2" jitter_ms="0":
    #!/usr/bin/env bash
    set -uo pipefail
    root="{{ justfile_directory() }}"
    nix develop --command cargo build -q -p posh || exit 1
    T="$(mktemp -d /tmp/posh-netem.XXXXXX)"
    trap 'rm -rf "$T"' EXIT
    mkdir -p "$T/bin"
    ln -sfn "$root/target/debug/posh" "$T/bin/posh"
    ln -sfn "$root/target/debug/posh" "$T/bin/posh-server"
    ln -sfn "$root/target/debug/posh" "$T/ph"
    {
      echo '#!/bin/sh'
      echo 'if [ "$1" = "-G" ]; then echo "hostname $3"; exit 0; fi'
      echo 'for last; do :; done'
      echo 'echo "$(date +%s%3N) ssh-stub start: $last" >>"$NETEM_T/ssh.log"'
      echo 'eval "$last"; rc=$?'
      echo 'echo "$(date +%s%3N) ssh-stub end rc=$rc" >>"$NETEM_T/ssh.log"'
      echo 'exit $rc'
    } >"$T/bin/ssh"
    printf '#!/bin/sh\necho READY_MARK\nexec /bin/sh\n' >"$T/bin/marksh"
    chmod +x "$T/bin/ssh" "$T/bin/marksh"
    cat >"$T/inner.sh" <<'INNER'
    set -uo pipefail
    ip link set lo up
    links="$(ip -o link show | awk -F': ' '{print $2}' | tr '\n' ' ')"
    if [ "$links" != "lo " ]; then echo "refusing: not an isolated netns (links: $links)"; exit 1; fi
    echo "netns links: $links"
    half=$((RTT / 2)); hj=$((JIT / 2)); args=()
    if [ "$half" -gt 0 ]; then args+=(delay "${half}ms"); [ "$hj" -gt 0 ] && args+=("${hj}ms"); fi
    [ "$LOSS" != 0 ] && args+=(loss "${LOSS}%")
    if [ "${#args[@]}" -gt 0 ]; then
      tc qdisc add dev lo root netem "${args[@]}" || { echo "netem unavailable"; exit 2; }
    fi
    echo "qdisc: $(tc qdisc show dev lo)"
    export TMUX_TMPDIR="$NETEM_T"
    TM=(tmux -L posh-netem)
    rel() { awk -v t0="$1" '{ts=$1; gsub(/[^0-9]/,"",ts); if (ts=="") next; $1=""; printf "  +%6d ms %s\n", ts - t0, $0}'; }
    attempt() { # $1 = label, $2 = POSH_DIR
      local d="$2" a="$NETEM_T/$1"; mkdir -p "$a"
      : >"$NETEM_T/ssh.log"
      "${TM[@]}" kill-server 2>/dev/null
      local t0; t0="$(date +%s%3N)"
      "${TM[@]}" new-session -d -s s -x 100 -y 30 \
        "env -u POSH_SESSION -u POSH_KEY -u TMUX -u SSH_CONNECTION -u SSH_CLIENT -u SSH_TTY PATH='$NETEM_T/bin':\"\$PATH\" SHELL='$NETEM_T/bin/marksh' \
          POSH_DIR='$d' POSH_GROUP=default POSH_MUX='$MUX' POSH_MUX_SESSIONS='$MUX' \
          POSH_DEBUG_LOG='$a/posh.log' NETEM_T='$NETEM_T' '$NETEM_T/ph' 127.0.0.1:bench 2>'$a/stderr.log'; \
          echo PH_EXITED_\$?; sleep 600"
      local t1="" now
      while :; do
        now="$(date +%s%3N)"
        if "${TM[@]}" capture-pane -p -t s 2>/dev/null | grep -q READY_MARK; then t1="$now"; break; fi
        if "${TM[@]}" capture-pane -p -t s 2>/dev/null | grep -q PH_EXITED_; then break; fi
        [ $((now - t0)) -gt 90000 ] && break
        sleep 0.02
      done
      if [ -n "$t1" ]; then echo "== $1: first screen after $((t1 - t0)) ms"; else echo "== $1: NO first screen (exited or >90 s)"; "${TM[@]}" capture-pane -p -t s | sed 's/^/  | /'; fi
      cat "$NETEM_T/ssh.log" "$a/posh.log" "$d"/mux/*.log 2>/dev/null | sed 's/^\[\([0-9]*\)\]/\1/' | sort -s -n -k1,1 | rel "$t0" | cut -c1-180
      [ -s "$a/stderr.log" ] && sed 's/^/  stderr: /' "$a/stderr.log" | cut -c1-200
      "${TM[@]}" kill-server 2>/dev/null
      sleep 1
    }
    for r in $(seq 1 "$RUNS"); do
      d="$NETEM_T/r$r"; mkdir -p "$d"; chmod 700 "$d"
      attempt "run$r-cold" "$d"
      attempt "run$r-warm" "$d"
    done
    INNER
    echo ">> rtt={{ rtt_ms }}ms jitter={{ jitter_ms }}ms loss={{ loss_pct }}% mux={{ mux }} runs={{ runs }}"
    env NETEM_T="$T" RTT='{{ rtt_ms }}' JIT='{{ jitter_ms }}' LOSS='{{ loss_pct }}' MUX='{{ mux }}' RUNS='{{ runs }}' \
      unshare --user --map-root-user --net --pid --fork --mount-proc bash "$T/inner.sh"

# The `ph host:` PICKER path under the same isolation as debug-netem-connect
# (private user+net+pid namespace, netem only on its own lo, refused unless
# `ip -o link` shows lo alone): a session `bench` is pre-created, then
# `ph 127.0.0.1:` runs, the picker's list probe completes, the recipe presses
# Enter on the first row (bench) the moment the picker is drawn, and the
# first screen is detected by the session's READY_MARK. Reports per attempt:
# total ms, list phase (start to picker drawn), connect phase (Enter to first
# screen), and how many ssh logins were FRESH vs SHARED.
#
# The ssh leg is MODELED, not measured: the stub `ssh` parses posh's argv and
# sleeps login_rtts x rtt_ms for a fresh login, or slave_rtts x rtt_ms when
# the argv carries a ControlPath whose (stub-tracked) master is still within
# its 60 s ControlPersist — the cost difference POSH_SSH_SHARE exists to buy.
# netem still impairs the real UDP leg. share=0 sets POSH_SSH_SHARE=0 (the
# old behaviour); share=1 is the default. COLD = fresh POSH_DIR (no endpoint,
# no master); WARM = the same dir right after (endpoint and master lingering).
# Needs the palette renderer (build-palette). Not a hermetic test; the
# before/after evidence for docs/plans/2026-11-04-slow-connect-poor-links.md.
#
# time the ph host: picker path (modeled ssh, netem UDP) in a private netns
[group("debug")]
debug-netem-picker rtt_ms="300" loss_pct="0" share="1" runs="2" login_rtts="8" slave_rtts="2": build-palette
    #!/usr/bin/env bash
    set -uo pipefail
    root="{{ justfile_directory() }}"
    nix develop --command cargo build -q -p posh || exit 1
    T="$(mktemp -d /tmp/posh-netem.XXXXXX)"
    trap 'rm -rf "$T"' EXIT
    mkdir -p "$T/bin" "$T/masters"
    ln -sfn "$root/target/debug/posh" "$T/bin/posh"
    ln -sfn "$root/target/debug/posh" "$T/bin/posh-server"
    ln -sfn "$root/target/debug/posh" "$T/ph"
    cat >"$T/bin/ssh" <<'STUB'
    #!/usr/bin/env bash
    # Modeled ssh: `-G` answers the dial resolver; otherwise parse options,
    # charge a fresh-login or shared-master cost, run the command locally.
    if [ "$1" = "-G" ]; then echo "hostname $3"; exit 0; fi
    cpath=""
    while [ $# -gt 0 ]; do
      case "$1" in
        -o) case "$2" in ControlPath=*) cpath="${2#ControlPath=}" ;; esac; shift 2 ;;
        -p|-l|-i|-F|-J) shift 2 ;;
        -*) shift ;;
        *) break ;;
      esac
    done
    target="$1"; shift
    [ "${1:-}" = "--" ] && shift
    kind=fresh; cost=$((NETEM_RTT * NETEM_LOGIN_RTTS))
    if [ -n "$cpath" ]; then
      m="$NETEM_T/masters/$(printf '%s' "${cpath%/%C}/$target" | tr '/' '_')"
      now="$(date +%s)"
      if [ -f "$m" ] && [ $((now - $(cat "$m"))) -lt 60 ]; then kind=shared; cost=$((NETEM_RTT * NETEM_SLAVE_RTTS)); fi
      echo "$now" >"$m"
    fi
    echo "$(date +%s%3N) ssh-stub $kind (${cost} ms modeled): $*" >>"$NETEM_T/ssh.log"
    sleep "$(awk -v c="$cost" 'BEGIN{printf "%.3f", c/1000}')"
    eval "$*"; rc=$?
    echo "$(date +%s%3N) ssh-stub end rc=$rc" >>"$NETEM_T/ssh.log"
    exit $rc
    STUB
    printf '#!/bin/sh\necho READY_MARK\nexec /bin/sh\n' >"$T/bin/marksh"
    chmod +x "$T/bin/ssh" "$T/bin/marksh"
    cat >"$T/inner.sh" <<'INNER'
    set -uo pipefail
    ip link set lo up
    links="$(ip -o link show | awk -F': ' '{print $2}' | tr '\n' ' ')"
    if [ "$links" != "lo " ]; then echo "refusing: not an isolated netns (links: $links)"; exit 1; fi
    echo "netns links: $links"
    half=$((NETEM_RTT / 2)); args=()
    [ "$half" -gt 0 ] && args+=(delay "${half}ms")
    [ "$LOSS" != 0 ] && args+=(loss "${LOSS}%")
    if [ "${#args[@]}" -gt 0 ]; then
      tc qdisc add dev lo root netem "${args[@]}" || { echo "netem unavailable"; exit 2; }
    fi
    echo "qdisc: $(tc qdisc show dev lo)"
    export TMUX_TMPDIR="$NETEM_T"
    TM=(tmux -L posh-netem-picker)
    iso="env -u POSH_SESSION -u POSH_KEY -u TMUX -u SSH_CONNECTION -u SSH_CLIENT -u SSH_TTY PATH='$NETEM_T/bin':\"\$PATH\" SHELL='$NETEM_T/bin/marksh' POSH_GROUP=default POSH_SSH_SHARE='$SHARE' POSH_PALETTE='$PAL' NETEM_T='$NETEM_T' NETEM_RTT='$NETEM_RTT' NETEM_LOGIN_RTTS='$NETEM_LOGIN_RTTS' NETEM_SLAVE_RTTS='$NETEM_SLAVE_RTTS'"
    attempt() { # $1 = label, $2 = POSH_DIR
      local d="$2" a="$NETEM_T/$1"; mkdir -p "$a"
      : >"$NETEM_T/ssh.log"
      "${TM[@]}" kill-server 2>/dev/null
      local t0 tp="" t1="" now
      t0="$(date +%s%3N)"
      "${TM[@]}" new-session -d -s s -x 100 -y 30 \
        "$iso POSH_DIR='$d' POSH_DEBUG_LOG='$a/posh.log' '$NETEM_T/ph' 127.0.0.1: 2>'$a/stderr.log'; echo PH_EXITED_\$?; sleep 600"
      while :; do
        now="$(date +%s%3N)"
        scr="$("${TM[@]}" capture-pane -p -t s 2>/dev/null)"
        if [ -z "$tp" ] && grep -q 'create new session' <<<"$scr"; then tp="$now"; "${TM[@]}" send-keys -t s Enter; fi
        if [ -n "$tp" ] && grep -q READY_MARK <<<"$scr"; then t1="$now"; break; fi
        grep -q PH_EXITED_ <<<"$scr" && break
        [ $((now - t0)) -gt 120000 ] && break
        sleep 0.02
      done
      fresh="$(grep -c 'ssh-stub fresh' "$NETEM_T/ssh.log")"; shared="$(grep -c 'ssh-stub shared' "$NETEM_T/ssh.log")"
      if [ -n "$t1" ]; then
        echo "== $1: total $((t1 - t0)) ms = list $((tp - t0)) ms + connect $((t1 - tp)) ms; ssh logins fresh=$fresh shared=$shared"
      else
        echo "== $1: NO first screen (picker at ${tp:-never}); ssh logins fresh=$fresh shared=$shared"
        "${TM[@]}" capture-pane -p -t s | grep -v '^$' | sed 's/^/  | /'
      fi
      cut -c1-170 "$NETEM_T/ssh.log" | sed 's/^/  /'
      [ -s "$a/stderr.log" ] && grep -v '^$' "$a/stderr.log" | sed 's/^/  stderr: /' | cut -c1-200
      "${TM[@]}" kill-server 2>/dev/null
      sleep 1
    }
    for r in $(seq 1 "$RUNS"); do
      d="$NETEM_T/r$r"; mkdir -p "$d"; chmod 700 "$d"
      env -u POSH_SESSION -u POSH_KEY POSH_DIR="$d" SHELL="$NETEM_T/bin/marksh" "$NETEM_T/bin/posh" attach --detach bench >/dev/null 2>&1
      rm -f "$NETEM_T"/masters/*
      attempt "run$r-cold" "$d"
      attempt "run$r-warm" "$d"
    done
    INNER
    echo ">> picker path: rtt={{ rtt_ms }}ms loss={{ loss_pct }}% share={{ share }} runs={{ runs }} (ssh modeled: fresh={{ login_rtts }} RTT, shared={{ slave_rtts }} RTT)"
    env NETEM_T="$T" NETEM_RTT='{{ rtt_ms }}' LOSS='{{ loss_pct }}' SHARE='{{ share }}' RUNS='{{ runs }}' \
      NETEM_LOGIN_RTTS='{{ login_rtts }}' NETEM_SLAVE_RTTS='{{ slave_rtts }}' \
      PAL="$root/result-posh-palette/bin/posh-palette" \
      unshare --user --map-root-user --net --pid --fork --mount-proc bash "$T/inner.sh"

# Measure posh over a very lossy, slow, thin link (posh#282): join time,
# key-to-echo time, and bytes on the wire per minute, under the same isolation
# as debug-netem-connect (private user+net+pid namespace, netem only on its own
# lo, refused unless `ip -o link` shows lo alone; the host's interfaces are
# never touched). netem gets `delay rtt_ms/2` (each packet crosses lo once, so
# the round trip is rtt_ms), `loss loss_pct%` per packet, and `rate rate_kbit`
# (0 = unlimited) — ONE queue for both directions, so the rate is shared, like
# a half-duplex radio link.
#
# ssh=real runs a REAL OpenSSH server inside the namespace (a throwaway host
# key and user key in the temp dir, no agent, no ~/.ssh read), so the bootstrap
# ssh legs pay their real TCP cost on the impaired link. The namespace's sshd
# runs as the invoking user in a nested user namespace (sshd refuses to run as
# a root it cannot drop). ssh=stub runs the remote command locally instead
# (posh's own cost only, as in debug-netem-connect).
#
# One cold join per run (fresh POSH_DIR, default mux path), then:
#   echo:   `echo_n` times, type `echo $((7000+i))` + Enter and time until the
#           pane shows a line that is exactly 700i (server output, which local
#           echo prediction cannot fake);
#   idle:   bytes through the qdisc over window_s seconds with a still screen;
#   active: bytes over window_s seconds while the session prints the time
#           once a second (a screen that changes every second).
# Bytes are the qdisc's offered traffic (Sent + dropped, both directions, ssh
# included during the join), scaled to a minute. tmout sets POSH_CONNECT_TMOUT
# (empty = posh's default). The last line of each run starts RESULT and is the
# row the posh#282 record tabulates; above it, the cold join's debug-log
# timeline as +ms from the start, which names the phase that stalls.
#
# measure join / key-to-echo / bytes-per-minute on an emulated lossy link (posh#282)
[group("explore")]
explore-lossy-link rtt_ms="1000" loss_pct="30" rate_kbit="50" ssh="real" runs="1" echo_n="5" window_s="60" tmout="" join_max_s="300" build="1":
    #!/usr/bin/env bash
    set -uo pipefail
    root="{{ justfile_directory() }}"
    # build=0 reuses target/debug/posh (no nix evaluation: for a host whose
    # memory is held by another gate)
    if [ '{{ build }}' = 1 ]; then nix develop --command cargo build -q -p posh || exit 1; fi
    [ -x "$root/target/debug/posh" ] || { echo "no target/debug/posh: run once with build=1"; exit 1; }
    real_ssh="$(command -v ssh)"; real_sshd="$(command -v sshd)"
    T="$(mktemp -d /tmp/posh-lossy.XXXXXX)"
    trap 'rm -rf "$T"' EXIT
    mkdir -p "$T/bin"
    ln -sfn "$root/target/debug/posh" "$T/bin/posh"
    ln -sfn "$root/target/debug/posh" "$T/bin/posh-server"
    ln -sfn "$root/target/debug/posh" "$T/ph"
    printf '#!/bin/sh\necho READY_MARK\nexec /bin/sh\n' >"$T/bin/marksh"
    if [ '{{ ssh }}' = real ]; then
      ssh-keygen -q -t ed25519 -N '' -f "$T/hostkey" && ssh-keygen -q -t ed25519 -N '' -f "$T/userkey" || exit 1
      cp "$T/userkey.pub" "$T/authorized_keys"
      {
        echo '#!/bin/sh'
        # the server side's own socket dir, never the host's default one
        # (unix sockets cross network namespaces)
        echo "export PATH='$T/bin':\"\$PATH\" SHELL='$T/bin/marksh' POSH_DIR='$T/remote' XDG_RUNTIME_DIR='$T' TMPDIR='$T'"
        echo 'unset SSH_CONNECTION SSH_CLIENT SSH_TTY'
        echo 'eval "$SSH_ORIGINAL_COMMAND"'
      } >"$T/remote-wrap"
      cat >"$T/sshd_config" <<EOF
    ListenAddress 127.0.0.1:2222
    HostKey $T/hostkey
    AuthorizedKeysFile $T/authorized_keys
    PidFile none
    StrictModes no
    UsePAM no
    PasswordAuthentication no
    KbdInteractiveAuthentication no
    PubkeyAuthentication yes
    ForceCommand $T/remote-wrap
    PrintMotd no
    EOF
      cat >"$T/ssh_config" <<EOF
    Host *
      Port 2222
      IdentityFile $T/userkey
      IdentitiesOnly yes
      IdentityAgent none
      UserKnownHostsFile $T/known_hosts
      StrictHostKeyChecking accept-new
      LogLevel ERROR
    EOF
      {
        echo '#!/bin/sh'
        echo 'echo "$(date +%s%3N) ssh start: $*" | cut -c1-160 >>"$LOSSY_T/ssh.log"'
        echo "'$real_ssh' -F '$T/ssh_config' \"\$@\"; rc=\$?"
        echo 'echo "$(date +%s%3N) ssh end rc=$rc" >>"$LOSSY_T/ssh.log"'
        echo 'exit $rc'
      } >"$T/bin/ssh"
    else
      {
        echo '#!/bin/sh'
        echo 'if [ "$1" = "-G" ]; then echo "hostname $3"; exit 0; fi'
        echo 'for last; do :; done'
        echo 'echo "$(date +%s%3N) ssh-stub start" >>"$LOSSY_T/ssh.log"'
        echo '( export POSH_DIR="$LOSSY_T/remote"; eval "$last" ); rc=$?'
        echo 'echo "$(date +%s%3N) ssh-stub end rc=$rc" >>"$LOSSY_T/ssh.log"'
        echo 'exit $rc'
      } >"$T/bin/ssh"
    fi
    chmod +x "$T/bin/ssh" "$T/bin/marksh" "$T/remote-wrap" 2>/dev/null
    cat >"$T/measure.sh" <<'MEASURE'
    set -uo pipefail
    T="$LOSSY_T"
    if [ "$SSHMODE" = real ]; then
      "$REAL_SSHD" -D -e -f "$T/sshd_config" 2>"$T/sshd.log" &
      sleep 0.5
    fi
    export TMUX_TMPDIR="$T"
    TM=(tmux -L posh-lossy)
    offered() { # Sent bytes + dropped packets of the netem qdisc on lo
      tc -s qdisc show dev lo | awk '/Sent/ {b=$2; p=$4; d=$7; gsub(/[^0-9]/,"",d); print b, p, d; exit}'
    }
    rel() { awk -v t0="$1" '{ts=$1; gsub(/[^0-9]/,"",ts); if (ts=="") next; $1=""; printf "  +%7d ms %s\n", ts - t0, $0}'; }
    scr() { "${TM[@]}" capture-pane -p -J -S -200 -t s 2>/dev/null; }
    tmo=""; [ -n "$TMOUT_S" ] && tmo="POSH_CONNECT_TMOUT='$TMOUT_S'"
    for r in $(seq 1 "$RUNS"); do
      d="$T/r$r"; mkdir -p "$d"; chmod 700 "$d"; : >"$T/ssh.log"
      "${TM[@]}" kill-server 2>/dev/null
      read -r b0 p0 x0 < <(offered)
      t0="$(date +%s%3N)"
      "${TM[@]}" new-session -d -s s -x 100 -y 30 \
        "env -u POSH_SESSION -u POSH_KEY -u TMUX -u SSH_CONNECTION -u SSH_CLIENT -u SSH_TTY -u SSH_AUTH_SOCK PATH='$T/bin':\"\$PATH\" SHELL='$T/bin/marksh' \
          POSH_DIR='$d' POSH_GROUP=default $tmo POSH_DEBUG_LOG='$d/posh.log' LOSSY_T='$T' '$T/ph' 127.0.0.1:bench 2>'$d/stderr.log'; \
          echo PH_EXITED_\$?; sleep 3600"
      t1=""
      while :; do
        now="$(date +%s%3N)"; s="$(scr)"
        if grep -q READY_MARK <<<"$s"; then t1="$now"; break; fi
        grep -q PH_EXITED_ <<<"$s" && break
        [ $((now - t0)) -gt $((JOIN_MAX * 1000)) ] && break
        sleep 0.05
      done
      read -r b1 p1 x1 < <(offered)
      join_ms="none"; [ -n "$t1" ] && join_ms=$((t1 - t0))
      echo "== run$r: join ${join_ms} ms; join traffic $((b1 - b0)) B sent, $((p1 - p0)) pkt sent, $((x1 - x0)) pkt dropped"
      cat "$T/ssh.log" "$d/posh.log" "$d"/mux/*.log 2>/dev/null | sed 's/^\[\([0-9]*\)\]/\1/' | sort -s -n -k1,1 | rel "$t0" | grep -v 'agent service' | cut -c1-170 | head -n 40
      [ -s "$d/stderr.log" ] && grep -v '^$' "$d/stderr.log" | sed 's/^/  stderr: /' | cut -c1-200 | head -n 10
      echos=""; idle_bpm="na"; active_bpm="na"
      if [ -n "$t1" ]; then
        for i in $(seq 1 "$ECHO_N"); do
          m=$((7000 + i)); te0="$(date +%s%3N)"; te=""
          "${TM[@]}" send-keys -t s -l "echo \$(($m))"; "${TM[@]}" send-keys -t s Enter
          while :; do
            now="$(date +%s%3N)"
            if scr | grep -qx "$m"; then te=$((now - te0)); break; fi
            [ $((now - te0)) -gt 120000 ] && break
            sleep 0.05
          done
          echos="$echos ${te:-none}"
        done
        read -r b2 p2 x2 < <(offered); sleep "$WINDOW"; read -r b3 p3 x3 < <(offered)
        idle_bpm=$(( (b3 - b2) * 60 / WINDOW ))
        "${TM[@]}" send-keys -t s -l 'while :; do date +%T; sleep 1; done'; "${TM[@]}" send-keys -t s Enter
        read -r b4 p4 x4 < <(offered); sleep "$WINDOW"; read -r b5 p5 x5 < <(offered)
        active_bpm=$(( (b5 - b4) * 60 / WINDOW ))
        echo "  idle: $(( (p3 - p2) * 60 / WINDOW )) pkt/min sent, $(( (x3 - x2) * 60 / WINDOW )) dropped; active: $(( (p5 - p4) * 60 / WINDOW )) pkt/min sent, $(( (x5 - x4) * 60 / WINDOW )) dropped"
        "${TM[@]}" send-keys -t s C-c
        sleep 3
      fi
      echo "  screen (last 6 lines):"; scr | grep -v '^$' | tail -n 6 | sed 's/^/  | /'
      # the viewer leaves; the session, the endpoint and the server stay
      "${TM[@]}" kill-server 2>/dev/null
      tg="$(date +%s%3N)"; echo "r$r $tg gone-start" >>"$T/marks"
      read -r b6 p6 x6 < <(offered); sleep "$WINDOW"; read -r b7 p7 x7 < <(offered)
      echo "r$r $(date +%s%3N) gone-end" >>"$T/marks"
      gone_bpm=$(( (b7 - b6) * 60 / WINDOW ))
      echo "  after the viewer left: $(( (p7 - p6) * 60 / WINDOW )) pkt/min sent, $(( (x7 - x6) * 60 / WINDOW )) dropped; posh log lines of that window:"
      cat "$d/posh.log" "$d"/mux/*.log "$T"/remote/*.log "$T"/remote/*/*.log 2>/dev/null | sed 's/^\[\([0-9]*\)\]/\1/' | sort -s -n -k1,1 \
        | awk -v a="$tg" '{ts=$1; gsub(/[^0-9]/,"",ts); if (ts != "" && ts >= a) print}' | rel "$tg" | grep -v '\[stats\]' | cut -c1-170 | head -n 25
      echo "RESULT rtt_ms=$RTT loss_pct=$LOSS rate_kbit=$RATE ssh=$SSHMODE run=$r join_ms=$join_ms echo_ms=[${echos# }] idle_B_per_min=$idle_bpm active_B_per_min=$active_bpm viewer_gone_B_per_min=$gone_bpm"
      # nothing of this run may load the link for the next one
      for n in ph posh posh-server; do pkill -x "$n" 2>/dev/null; done
      pkill -f "ControlPath=$T/" 2>/dev/null
      sleep 2
      rm -rf "$T/remote"
    done
    MEASURE
    cat >"$T/inner.sh" <<'INNER'
    set -uo pipefail
    ip link set lo up
    links="$(ip -o link show | awk -F': ' '{print $2}' | tr '\n' ' ')"
    if [ "$links" != "lo " ]; then echo "refusing: not an isolated netns (links: $links)"; exit 1; fi
    half=$((RTT / 2)); args=()
    [ "$half" -gt 0 ] && args+=(delay "${half}ms")
    [ "$LOSS" != 0 ] && args+=(loss "${LOSS}%")
    [ "$RATE" != 0 ] && args+=(rate "${RATE}kbit")
    # netem with no impairment still gives the qdisc counters the measure reads
    tc qdisc add dev lo root netem "${args[@]}" || { echo "netem unavailable"; exit 2; }
    echo "qdisc: $(tc qdisc show dev lo)"
    # the capture needs this namespace's root; it sees what netem delivered
    : >"$LOSSY_T/marks"
    tcpdump -i lo -n -tt -l udp >"$LOSSY_T/pcap.txt" 2>/dev/null &
    cap=$!
    sleep 0.5
    # sshd will not run as a root it cannot drop: measure as the invoking user
    unshare --user --map-user="$OUTER_UID" --map-group="$OUTER_GID" bash "$LOSSY_T/measure.sh"
    kill "$cap" 2>/dev/null; wait "$cap" 2>/dev/null
    # who sends after the viewer left: delivered UDP packets and bytes per flow
    while read -r run start; do
      end="$(awk -v r="$run" '$1 == r && $3 == "gone-end" {print $2}' "$LOSSY_T/marks")"
      echo "== $run, after the viewer left: delivered UDP by flow (packets, bytes)"
      awk -v a="$start" -v b="$end" '{t=$1*1000; if (t < a || t > b) next; f=$3" > "$5; sub(/:$/,"",f); n[f]++; s[f]+=$NF}
        END {for (f in n) printf "  %6d pkt %8d B  %s\n", n[f], s[f], f}' "$LOSSY_T/pcap.txt" | sort -rn | head -n 8
      echo "  delivered UDP packets per 5 s after the viewer left (all flows), and the commonest lengths:"
      awk -v a="$start" -v b="$end" '{t=$1*1000; if (t < a || t > b) next; k=int((t-a)/5000); n[k]++; l[$NF]++}
        END {for (k=0;k<=int((b-a)/5000);k++) printf "  %d", n[k]; print ""; for (x in l) printf "  len %s: %d\n", x, l[x]}' "$LOSSY_T/pcap.txt" \
        | { IFS= read -r first; echo "$first"; sort -t: -k2 -rn | head -n 4; }
    done < <(awk '$3 == "gone-start" {print $1, $2}' "$LOSSY_T/marks")
    INNER
    echo ">> rtt={{ rtt_ms }}ms loss={{ loss_pct }}% rate={{ rate_kbit }}kbit ssh={{ ssh }} runs={{ runs }} window={{ window_s }}s"
    env LOSSY_T="$T" RTT='{{ rtt_ms }}' LOSS='{{ loss_pct }}' RATE='{{ rate_kbit }}' SSHMODE='{{ ssh }}' RUNS='{{ runs }}' \
      ECHO_N='{{ echo_n }}' WINDOW='{{ window_s }}' TMOUT_S='{{ tmout }}' JOIN_MAX='{{ join_max_s }}' \
      REAL_SSHD="$real_sshd" OUTER_UID="$(id -u)" OUTER_GID="$(id -g)" \
      unshare --user --map-root-user --net --pid --fork --mount-proc bash "$T/inner.sh"

# Time the FDR 0026 handshake MODEL (posh#281) on the same emulated link as
# explore-lossy-link: a private user+net+pid namespace, netem only on its own
# lo (refused unless `ip -o link` shows lo alone), `delay rtt_ms/2`,
# `loss loss_pct%`, `rate rate_kbit` on one shared queue. The model
# (scripts/explore-handshake-model.rs, std-only, built here with rustc into the
# temp dir, never shipped) carries no cryptography: `flights` lists the
# handshake's flights as COUNTxBYTES, alternating client and server, and the
# client resends its current flight whole every resend_ms (`dup` copies of each
# datagram, 20 ms apart) until the server's answer is complete. The designs of
# FDR 0026 as flights:
#   B, one round trip:          1x1000,1x300
#   B, under load (cookie):     1x1000,1x80,1x1000,1x300
#   B, first contact:           1x1200,2x1100,1x1000,1x300
#   B, post-quantum hybrid:     2x1150,2x1150
#   Q, QUIC-shaped mutual TLS:  1x1200,3x1100,2x1000,1x100
#   N, Noise IK:                1x900,1x150
#   N, PQ with IKpsk2+ML-KEM:   2x1150,1x200
#   N, PQ with IKnoss+mlkem:    4x1150,3x800 (resend_ms 3000)
#   C, chat already connected:  tcp:1:1200:600
#   C, chat connection anew:    tcp:5:500:1500:cold
# A `tcp:ROUNDS:REQ:RESP[:cold]` flights value models a TCP exchange instead
# (ROUNDS request/response round trips over one connection; `cold` times a
# new connection per trial, else one is made before the trials); its `sent`
# is 0, since the kernel does the resending.
# Each trial prints `TRIAL n ms=<join|none> sent=<n>`; the last line, RESULT,
# gives the median, the 90th percentile and the failures over `trials`. The
# ssh rows to compare with are in ADR 0010.
#
# time the no-ssh handshake model on an emulated lossy link (posh#281)
[group("explore")]
explore-handshake-model rtt_ms="1000" loss_pct="30" rate_kbit="50" flights="1x1000,1x300" trials="40" dup="1" resend_ms="1000" give_up_ms="60000":
    #!/usr/bin/env bash
    set -uo pipefail
    root="{{ justfile_directory() }}"
    T="$(mktemp -d /tmp/posh-hsmodel.XXXXXX)"
    trap 'rm -rf "$T"' EXIT
    rustc -O --edition 2021 -o "$T/hsmodel" "$root/scripts/explore-handshake-model.rs" || exit 1
    cat >"$T/inner.sh" <<'INNER'
    set -uo pipefail
    ip link set lo up
    links="$(ip -o link show | awk -F': ' '{print $2}' | tr '\n' ' ')"
    if [ "$links" != "lo " ]; then echo "refusing: not an isolated netns (links: $links)"; exit 1; fi
    half=$((RTT / 2)); args=()
    [ "$half" -gt 0 ] && args+=(delay "${half}ms")
    [ "$LOSS" != 0 ] && args+=(loss "${LOSS}%")
    [ "$RATE" != 0 ] && args+=(rate "${RATE}kbit")
    tc qdisc add dev lo root netem "${args[@]}" || { echo "netem unavailable"; exit 2; }
    echo "qdisc: $(tc qdisc show dev lo)"
    "$HS/hsmodel" server 4433 "$FLIGHTS" 2>"$HS/server.log" &
    sleep 0.3
    "$HS/hsmodel" client 127.0.0.1:4433 "$FLIGHTS" "$DUP" "$RESEND" "$GIVEUP" "$TRIALS" | tee "$HS/trials.txt"
    tail -n 1 "$HS/server.log" | sed 's/^/  /'
    awk -v rtt="$RTT" -v loss="$LOSS" -v rate="$RATE" -v fl="$FLIGHTS" -v dup="$DUP" -v rs="$RESEND" '
      { split($3, a, "="); split($4, b, "="); s += b[2]; n++; if (a[2] == "none") f++; else v[++k] = a[2] + 0 }
      END { asort(v); med = k ? v[int((k + 1) / 2)] : "none"; p90 = k ? v[int(k * 0.9 + 0.999)] : "none"
            printf "RESULT rtt_ms=%s loss_pct=%s rate_kbit=%s flights=%s dup=%s resend_ms=%s trials=%d median_ms=%s p90_ms=%s max_ms=%s failed=%d mean_sent=%.1f\n",
              rtt, loss, rate, fl, dup, rs, n, med, p90, (k ? v[k] : "none"), f, s / n }' "$HS/trials.txt"
    INNER
    echo ">> rtt={{ rtt_ms }}ms loss={{ loss_pct }}% rate={{ rate_kbit }}kbit flights={{ flights }} dup={{ dup }} resend={{ resend_ms }}ms trials={{ trials }}"
    env HS="$T" RTT='{{ rtt_ms }}' LOSS='{{ loss_pct }}' RATE='{{ rate_kbit }}' FLIGHTS='{{ flights }}' DUP='{{ dup }}' \
      RESEND='{{ resend_ms }}' GIVEUP='{{ give_up_ms }}' TRIALS='{{ trials }}' \
      unshare --user --map-root-user --net --pid --fork --mount-proc bash "$T/inner.sh"

# Print the OpenSSH ssh_config(5) paragraphs that POSH_SSH_SHARE relies on
# (ControlMaster, ControlPath, ControlPersist, ServerAliveInterval,
# ServerAliveCountMax), from the man output of the ssh on PATH. Use when
# reasoning about shared-master failure modes: ssh_config(5) is not on the
# agent's MANPATH. Read-only; no network.
#
# print the ssh_config(5) connection-sharing paragraphs of the installed OpenSSH
[group("debug")]
debug-ssh-config-sharing-doc:
    #!/usr/bin/env bash
    set -euo pipefail
    ssh_bin="$(readlink -f "$(command -v ssh)")"
    drv="$(nix-store --query --deriver "$ssh_bin")"
    man_out="$(nix derivation show "$drv" 2>/dev/null | jq -r '.. | objects | select((.outputs? | type) == "object") | .outputs.man.path? // empty' | head -n1)"
    case "$man_out" in /nix/store/*) : ;; *) man_out="/nix/store/$man_out" ;; esac
    page="$man_out/share/man/man5/ssh_config.5.gz"
    [ -f "$page" ] || nix-store --realise "$man_out" >/dev/null
    "$(command -v ssh)" -V
    MANWIDTH=100 man -l "$page" 2>/dev/null | col -b |
      awk '/^     (ControlMaster|ControlPath|ControlPersist|ServerAliveCountMax|ServerAliveInterval)$/ {p=1} /^     [A-Z][A-Za-z]+$/ && !/Control|ServerAlive/ {p=0} p'

# Provoke the FDR 0016 stacked-switch flow end-to-end in a detached tmux pane, to
# see whether the two reported symptoms reproduce: (1) after a keep-switch a->b,
# does b's palette offer "Back to a"? (2) does exiting b auto-pop back to a?
# Attaches to `a` via the `ph` FRONT DOOR so run()'s in-process re-attach loop is
# engaged — the stack is a process-local static, and ONLY that loop populates it.
#
# ISOLATION (the whole recipe MUST stay off the operator's real sessions — an
# earlier version leaked POSH_DIR + POSH_SESSION and re-homed the caller's own
# viewport, disconnecting it):
#   - POSH_DIR="$dir/posh" is the socket-base knob (POSH_DIR wins over
#     XDG_RUNTIME_DIR; session/mod.rs:22), so every session/socket lives in the
#     throwaway dir. A guard refuses to run unless POSH_DIR is under .tmp.
#   - `env -u POSH_SESSION -u POSH_KEY` on EVERY posh/ph invocation: with
#     POSH_SESSION set, `ph a` takes the in-session re-home branch and switches
#     the ENCLOSING session instead of attaching (session/client.rs:163) — the
#     exact bug that consumed the caller's session. Unset, `ph a` is a genuine
#     standalone attach through run().
#   - a DEDICATED tmux server socket (`tmux -L posh-phstack`) started by this
#     recipe, so the pane's env comes from here (not a pre-existing tmux
#     server's globals) and the operator's own tmux is never touched.
# Two detached local sessions with distinct banners; `cat` keeps each alive so a
# Ctrl-D (0x04) EOF is how we exit b. The pane is captured at each step and the
# debug log dumped; interactive picker navigation is timing-sensitive, so read
# the captures rather than trusting a single run. Best-effort; not a hermetic test.
#
# drive the stacked-switch flow in an isolated tmux pane; capture whether Back/auto-pop work
[group("debug")]
debug-ph-stack-repro: build-palette
    #!/usr/bin/env bash
    set -uo pipefail
    root="{{ justfile_directory() }}"
    dir="$root/.tmp/phstack"
    sock="$dir/posh"
    # Guard: never run against anything but the throwaway socket base.
    case "$sock" in "$root"/.tmp/*/posh) : ;; *) echo "refusing: POSH_DIR '$sock' not under .tmp"; exit 1 ;; esac
    rm -rf "$dir"; mkdir -p "$sock"; chmod 700 "$dir" "$sock"
    log="$dir/posh.log"
    nix develop --command cargo build -p posh
    P="$root/target/debug/posh"
    ln -sfn "$P" "$dir/ph"
    pal="$root/result-posh-palette/bin/posh-palette"
    # Isolated env for every posh/ph invocation: throwaway socket base, no
    # enclosing-session leakage (the two isolation failures documented above).
    iso=(env -u POSH_SESSION -u POSH_KEY "POSH_DIR=$sock" POSH_GROUP=default "POSH_DEBUG_LOG=$log" "POSH_PALETTE=$pal")
    TM=(tmux -L posh-phstack)
    "${TM[@]}" kill-server 2>/dev/null || true
    # Two detached local sessions with distinct banners; `cat` keeps each alive
    # (a later Ctrl-D EOF ends it — that is how we "exit" b to test auto-pop).
    "${iso[@]}" "$P" attach --detach a -- bash --norc -c 'echo ===PANE_A===; cat' || true
    "${iso[@]}" "$P" attach --detach b -- bash --norc -c 'echo ===PANE_B===; cat' || true
    echo "== sessions (isolated POSH_DIR=$sock) =="; "${iso[@]}" "$P" list || true; echo
    # The pane command re-applies the isolated env inline (a fresh tmux -L server
    # inherits this recipe's env, but be explicit — this is the safety boundary).
    "${TM[@]}" new-session -d -s s -x 100 -y 30 \
      "env -u POSH_SESSION -u POSH_KEY POSH_DIR='$sock' POSH_GROUP=default POSH_PALETTE='$pal' POSH_DEBUG_LOG='$log' \
        '$dir/ph' a 2>'$dir/stderr.log'; echo PH_EXITED_\$?; sleep 120"
    sleep 4
    cap() { echo "== $1 =="; "${TM[@]}" capture-pane -p -t s 2>/dev/null; echo; }
    key() { "${TM[@]}" send-keys -t s "$@"; }
    cap "attached to a (expect ===PANE_A===)"
    # Ctrl-^ (0x1e) opens the palette; navigate to the switch/picker from there.
    key -H 1e; sleep 1; cap "palette on a"
    key Enter; sleep 1; cap "after Enter (session picker?)"
    key b;     sleep 1; cap "picker filtered to b"
    key Enter; sleep 1; cap "leave question (keep/kill/cancel)"
    # "Keep it running" is the first answer -> keep-switch, pushes a onto the stack.
    key Enter; sleep 3; cap "after keep-switch (expect ===PANE_B===)"
    # SYMPTOM 1: on b, does the palette offer "Back to a"?
    key -H 1e; sleep 1; cap "palette on b (SYMPTOM 1: expect 'Back to a')"
    key Escape; sleep 1
    # SYMPTOM 2: exit b (Ctrl-D EOF to cat) -> Ended -> auto-pop back to a.
    key -H 04; sleep 3
    cap "after exiting b (SYMPTOM 2: expect auto-pop to a, ===PANE_A===)"
    echo "== posh debug log (tail) =="; tail -n 120 "$log" 2>/dev/null || true; echo
    echo "== stderr =="; cat "$dir/stderr.log" 2>/dev/null || true
    # Teardown: kill the dedicated tmux server and both isolated sessions.
    "${TM[@]}" kill-server 2>/dev/null || true
    "${iso[@]}" "$P" kill a 2>/dev/null || true
    "${iso[@]}" "$P" kill b 2>/dev/null || true

# Verify push-cmd (FDR 0020) end to end in a detached tmux pane, with the same
# isolation as debug-ph-stack-repro (throwaway POSH_DIR under .tmp, no
# POSH_SESSION/POSH_KEY leakage, a dedicated `tmux -L posh-pushcmd` server).
# The pane attaches to session `a` (an interactive bash in $dir/work) through
# the `ph` front door, so the in-process FDR 0016 stack is live.
#   (a) PALETTE: Ctrl-^, filter "Push", Enter -> the daemon creates an
#       anonymous s-N running POSH_ESCAPE_CMD (bash) in a's directory and
#       re-homes the viewport (RFC 0016). The capture should show $dir/work
#       and s-1 from `pwd; echo $POSH_SESSION`; then `exit` pops back to `a`
#       under the pop notice "ended (exit 0)".
#   (b) CLI: inside `a`, `cd /tmp && posh start -- sh -c 'pwd; sleep 2; exit 3'`
#       -> the child prints /tmp (captured mid-sleep), then pops back with
#       "ended (exit 3)".
# Failure signatures: the palette shows "Shell out" instead of "Push shell"
# (no offer: the daemon or client predates RFC 0016, or the palette renderer is
# stale — this recipe builds it); no switch after Enter (request lost: read the
# debug log for "push-cmd:"); a notice without a status (FDR 0020 notice
# regression). Timing-sensitive; read the captures. Not a hermetic test.
#
# verify palette and CLI push-cmd in an isolated tmux pane
[group("debug")]
debug-verify-push-cmd: build-palette
    #!/usr/bin/env bash
    set -uo pipefail
    root="{{ justfile_directory() }}"
    dir="$root/.tmp/pushcmd"
    sock="$dir/posh"
    case "$sock" in "$root"/.tmp/*/posh) : ;; *) echo "refusing: POSH_DIR '$sock' not under .tmp"; exit 1 ;; esac
    rm -rf "$dir"; mkdir -p "$sock" "$dir/work"; chmod 700 "$dir" "$sock"
    log="$dir/posh.log"
    nix develop --command cargo build -p posh
    P="$root/target/debug/posh"
    ln -sfn "$P" "$dir/ph"
    pal="$root/result-posh-palette/bin/posh-palette"
    # The daemon inherits POSH_ESCAPE_CMD and PATH from the creating CLI, so
    # the pushed shell is a plain bash and `posh` resolves inside `a`.
    iso=(env -u POSH_SESSION -u POSH_KEY "POSH_DIR=$sock" POSH_GROUP=default "POSH_DEBUG_LOG=$log"
      "POSH_PALETTE=$pal" "POSH_ESCAPE_CMD=bash --norc" "PATH=$root/target/debug:$PATH")
    TM=(tmux -L posh-pushcmd)
    "${TM[@]}" kill-server 2>/dev/null || true
    (cd "$dir/work" && "${iso[@]}" PS1='a$ ' "$P" attach --detach a -- bash --norc -i) || true
    "${TM[@]}" new-session -d -s s -x 100 -y 30 \
      "env -u POSH_SESSION -u POSH_KEY POSH_DIR='$sock' POSH_GROUP=default POSH_PALETTE='$pal' POSH_DEBUG_LOG='$log' \
        '$dir/ph' a 2>'$dir/stderr.log'; echo PH_EXITED_\$?; sleep 120"
    sleep 4
    cap() { echo "== $1 =="; "${TM[@]}" capture-pane -p -t s 2>/dev/null | sed '/^$/d'; echo; }
    key() { "${TM[@]}" send-keys -t s "$@"; }
    cap "attached to a"
    # (a) palette push
    key -H 1e; sleep 1; cap "palette on a (expect 'Push shell', no 'Shell out')"
    key -l Push; sleep 1; key Enter; sleep 3
    key -l 'pwd; echo $POSH_SESSION'; key Enter; sleep 1
    cap "pushed shell (expect $dir/work and s-1)"
    key -l exit; key Enter; sleep 3
    cap "popped back (expect notice 'ended (exit 0)')"
    key Escape; sleep 1
    # (b) CLI push
    key -l "cd /tmp && posh start -- sh -c 'pwd; sleep 2; exit 3'"; key Enter; sleep 1
    cap "CLI-pushed child (expect /tmp)"
    sleep 4
    cap "popped back (expect notice 'ended (exit 3)')"
    key Escape; sleep 1
    echo "== sessions =="; "${iso[@]}" "$P" list || true; echo
    echo "== push-cmd log lines =="; grep -a 'push-cmd' "$dir"/posh/default/*.log "$log" 2>/dev/null || true; echo
    echo "== stderr =="; cat "$dir/stderr.log" 2>/dev/null || true
    "${TM[@]}" kill-server 2>/dev/null || true
    for s in $("${iso[@]}" "$P" list --short 2>/dev/null); do "${iso[@]}" "$P" kill "$s" >/dev/null 2>&1 || true; done

# Chase an intermittent unit-test failure that only shows under the FULL,
# parallel `posh` bin suite (posh#203: passes alone, fails together). Runs the
# whole suite up to RUNS times, stopping at the first failing run and printing
# only its failures section — where a test's own diagnostics (e.g. the #203
# descendant/PTY dump) land. "no failure in N runs" is the other outcome.
# FILTER narrows each run to cargo's name filter (e.g. `session::daemon`) so a
# flake confined to one module is chased without paying for the whole suite.
#
# rerun the posh bin suite (or a FILTER of it) until a run fails (flake hunting)
[group("debug")]
debug-cargo-flake runs="8" filter="":
    #!/usr/bin/env bash
    set -uo pipefail
    cd '{{ justfile_directory() }}'
    nix develop --command cargo test -p posh --bin posh --no-run -q 2>/dev/null
    for i in $(seq 1 {{ runs }}); do
      out=$(nix develop --command cargo test -p posh --bin posh -q '{{ filter }}' 2>&1)
      if ! grep -q 'test result: ok' <<<"$out"; then
        echo ">> run $i FAILED"
        sed -n '/^failures:/,$p' <<<"$out"
        exit 1
      fi
      echo ">> run $i ok"
    done
    echo ">> no failure in {{ runs }} runs"

# Prove SSH agent forwarding end-to-end (FDR 0004): run the #[ignore]'d agent
# E2E tests in remote/server.rs, in three layers — the synthetic byte
# round-trip; the REAL ssh-agent `ssh-add -l` round-trip (in-thread
# server_loop); and the REAL detached `posh server -A` PROCESS forwarding to an
# in-process pump client. Each loads a real ssh-agent and asserts the key
# round-trips through the forwarded socket. Plus the mux M1 lane (FDR 0014,
# remote/mux.rs): the REAL `posh server agent` process + the real mux_loop,
# two concurrent invocations on one endpoint, one killed — `ssh-add -l`
# through the remote agent/sock keeps succeeding with zero handoff window
# (the posh#136 promotion-criteria E2E). Needs the posh binary plus
# ssh-keygen/ssh-agent/ssh-add, absent from the hermetic sandbox (hence
# #[ignore]). Debug-only; the hermetic gate is build-rust.
#
# run the ignored SSH agent-forwarding end-to-end tests
[group("debug")]
debug-agent-e2e:
    nix develop --command cargo test -p posh --bin posh -- --ignored agent_forward --nocapture

# Local TCP port forwarding (FDR 0023 / RFC 0017): the end-to-end tests in
# remote/mux/forward_e2e.rs, with their measurements printed. Everything
# between the two TCP sockets is production code — the real mux_loop (which
# owns the -L listeners) and the real mux_peer_loop (which connects to the
# targets) over loopback UDP, through the loadprobe impairment relay where a
# test wants loss or an address change. Hermetic: these run in the merge gate
# too (they are not #[ignore]d); this recipe exists for the `[forward]` line
# the bulk test prints (keystrokes acknowledged during the transfer, the
# slowest one, and the endpoint's status line with fwd_tx/fwd_rx/fwd_retx).
# The agent dev-loop for forward.rs and the forward wiring in mux.rs/server.rs.
#
# run the port-forwarding end-to-end tests and print their measurements
[group("debug")]
debug-forward-e2e:
    nix develop --command cargo test -p posh --bin posh forward -- --nocapture

# Perf probe (prediction perf followups #13/#15): time the per-frame client
# apply costs at representative sizes, in release. Runs both probes in
# perf_probe.rs: the DumpDiff reparse + compose (Snapshot::from_term) baseline,
# and the #15 MorphDelta incremental apply (process(escapes)) vs DumpDiff
# reparse comparison. Drives the measure-first perf work so optimization isn't
# speculative. Debug-only; the hermetic gate is build-rust.
#
# time the per-frame client apply costs in release
[group("debug")]
debug-perf-compose:
    nix develop --command cargo test -p posh --release remote::perf_probe -- --ignored --nocapture

# Look-alike local echo prototype (FDR 0006 render-style idea): a fake shell
# line in THIS terminal where each typed character shows at once as a rotating
# homoglyph (posh_proto::lookalike) and snaps to the real glyph after a
# simulated round trip. For eyeballing the effect before wiring it in as a
# POSH_PREDICTION_RENDER style. No posh, no network.
#
# run the look-alike echo demo in this terminal (rtt ms, rotation period ms)
[group("debug")]
debug-lookalike-echo rtt="800" period="150":
    nix develop --command cargo run -q -p posh-proto --example lookalike_echo -- {{ rtt }} {{ period }}

# Local-echo hot path (FDR 0006): per predictor, what one keystroke costs from
# on_user_byte through the compose to the tty diff, at steady-state typing, in
# release. The offline half of the client's `time-to-paint` gauge (palette
# "Show echo prediction stats" / SIGUSR2 `paint(...)` / `[stats] paint_us=`),
# which adds the tty write and the loop's other work. `never` is the floor
# every model pays; compare a model's `predict` column against it.
#
# time one keystroke's local-echo predict + compose + diff per predictor, in release
[group("debug")]
debug-perf-echo:
    nix develop --command cargo test -p posh --release remote::perf_probe::perf_echo -- --ignored --nocapture

# Loaded-mux measurement (posh#143/#144, RFC 0011 §9.2/§9.3): N synthetic
# sessions + bulk agent channels over the real transport through an
# in-process impairment relay (delay/loss/bottleneck-queue), printing the
# LoadReports the congestion/flow-control decisions quote. Release build
# (timing), --test-threads=1 (fixed loopback UDP port ranges + wall-clock
# measurement). Debug-only; the hermetic gate is build-rust.
#
# run the loaded-mux transport measurement scenarios
[group("debug")]
debug-mux-load:
    nix develop --command cargo test -p posh --release remote::loadprobe -- --ignored --nocapture --test-threads=1

# Prove poshterity replay determinism (poshterity phase 5, #61): `poshterity assert`
# the committed VT100 emulation fixture against its golden N times (default 50)
# and fail loudly on the first mismatch. Zero flakes is the headline of the
# deterministic replacement for the mosh tests' tmux capture-pane + sleep race.
#
# assert poshterity replay determinism over N runs
[group("debug")]
debug-replay-loop n="50":
    nix develop --command bash -c ' \
      set -euo pipefail; \
      cargo build -q -p poshterity; \
      f=crates/poshterity/tests/fixtures/emulation-attributes-vt100; \
      for i in $(seq 1 {{ n }}); do \
        ./target/debug/poshterity assert "$f.castx" --golden "$f.grid" \
          || { echo "FLAKE at iteration $i"; exit 1; }; \
      done; \
      echo "{{ n }}/{{ n }} deterministic, zero flakes"'

# Run go against the posht tool via nixpkgs (no Go in the devShell yet —
# posht is a standalone static TUI, see docs/posht.md / PR #38).
#
# run go against the posht tool via nixpkgs
[group("debug")]
debug-go *ARGS:
    nix shell nixpkgs#go --command bash -c 'cd posht && go {{ ARGS }}'

# Verify POSH_GRAB_MOUSE (#50) end-to-end over a LOCAL loopback server+client
# pair, using freshly-built worktree binaries (the profile posh may predate the
# change). Runs posht inside the session; the client takes over your terminal,
# so run it in the terminal you want to test (e.g. kitty). GRAB is on|off —
# run both and compare the altscroll receipt in ~/.local/log/posht/. ARGS go
# to posht (default: --only altscroll). Quit posht normally; detach the client
# with Ctrl-^ then "." . Debug-only; the hermetic gate is build-rust.
#
# verify POSH_GRAB_MOUSE over a local loopback server+client pair
[group("debug")]
debug-verify-grab grab="on" *ARGS:
    #!/usr/bin/env bash
    set -euo pipefail
    cd '{{ justfile_directory() }}'
    args='{{ ARGS }}'; [ -n "$args" ] || args='--only altscroll'
    nix develop --command cargo build -p posh
    nix shell nixpkgs#go --command bash -c 'cd posht && go build -o posht .'
    posh=target/debug/posh
    # Start the loopback server running posht; it prints "POSH CONNECT <port>
    # <key>" then detaches. Capture that line from a fifo.
    fifo=$(mktemp -u); mkfifo "$fifo"; trap 'rm -f "$fifo"' EXIT
    "$posh" server new -4 -- "$PWD/posht/posht" $args >"$fifo" &
    read -r _ _ port key < <(grep -m1 '^POSH CONNECT ' "$fifo")
    echo ">> connecting client (POSH_GRAB_MOUSE={{ grab }}) to 127.0.0.1:$port" >&2
    POSH_KEY="$key" POSH_GRAB_MOUSE='{{ grab }}' exec "$posh" client -4 127.0.0.1 "$port"

# Run the posht rawkeys probe inside a LOCAL `posh attach` session, using
# freshly-built worktree binaries, to see whether the frame path
# (FrameRenderer/MouseFilter/mode-sync) alters key bytes (the Shift+Enter
# question, posh#126). ARGS go to posht (default: --only rawkeys). The former
# `frames=0` legacy arm is gone: the daemon-side POSH_SESSION_FRAMES gate was
# retired (posh#171), so the raw-Tag::Output comparison now needs a pre-frames
# posh binary on the daemon side (`debug-posh-mux-repro-*`'s posh_bin pattern).
# The receipt is written to a stable path and `cat` to your OUTER terminal AFTER
# the session exits — the in-session summary is wiped when posht's alt-screen
# tears down, so the file is the durable record. Runs in an isolated POSH_DIR,
# cleaned up on exit; the client takes over your terminal, so run it in the
# terminal you want to test (e.g. kitty). Quit posht normally, then detach with
# Ctrl-\ (the local session detach key). Debug-only; the hermetic gate is
# build-rust.
#
# run the posht rawkeys probe inside a local posh attach session (frame path)
[group("debug")]
debug-verify-session-frames *ARGS:
    #!/usr/bin/env bash
    set -euo pipefail
    cd '{{ justfile_directory() }}'
    args='{{ ARGS }}'; [ -n "$args" ] || args='--only rawkeys'
    nix develop --command cargo build -p posh
    nix shell nixpkgs#go --command bash -c 'cd posht && go build -o posht .'
    posh="$PWD/target/debug/posh"
    dir=$(mktemp -d); export POSH_DIR="$dir"
    name='rawkeys-frames'
    # Receipt path OUTSIDE POSH_DIR so the trap's rm -rf doesn't take it; posht
    # writes it to the real filesystem (not through posh's tty), so it survives
    # the alt-screen teardown that wipes the on-screen summary.
    receipt="$PWD/.tmp/rawkeys-frames.json"; mkdir -p "$PWD/.tmp"
    trap '"$posh" kill "$name" 2>/dev/null || true; rm -rf "$dir"' EXIT
    echo ">> FRAME path (a current daemon always frames a frame-capable client)" >&2
    echo ">> attaching local session '$name' running posht $args" >&2
    echo ">> receipt -> $receipt (printed below after you exit)" >&2
    # NOT exec: control returns here after the client exits, so we can print the
    # receipt to the OUTER terminal where it persists in scrollback.
    "$posh" attach "$name" -- "$PWD/posht/posht" $args --json "$receipt" || true
    echo >&2; echo ">> ===== rawkeys receipt (frames) =====" >&2
    if [ -s "$receipt" ]; then cat "$receipt"; else echo "(no receipt written)" >&2; fi

# The REMOTE analog of debug-verify-session-frames: run posht --only rawkeys as
# the session command over a LOOPBACK roaming server+client pair (posh server new
# + posh client on 127.0.0.1), so the ROAMING transport and the remote client's
# escape loop (remote/client.rs) are in the path — not the local session client.
# This is the posh#131 probe: (1) does the roaming server ANSWER the kitty query
# (receipt `kitty_flags` non-"(no reply...)" ⇒ yes, so an in-session app enables
# kitty and Ctrl-^ arrives as CSI-u 54;5u), and (2) at the Ctrl+^ prompt, does the
# remote client OPEN THE PALETTE (⇒ no `Ctrl+^` hex line in the receipt, the key
# was intercepted) or PASS IT THROUGH (⇒ a `\x1b[54;5u` line, the #131 bug). Runs
# in an isolated POSH_DIR; the client takes over your terminal, so run it in the
# terminal you want to test (e.g. kitty). Quit posht (q), then detach the client
# with Ctrl-^ then "." (the mosh quit sequence). Debug-only; the hermetic gate is
# build-rust.
#
# run the posht rawkeys probe over a loopback roaming pair
[group("debug")]
debug-verify-remote-rawkeys *ARGS:
    #!/usr/bin/env bash
    set -euo pipefail
    cd '{{ justfile_directory() }}'
    args='{{ ARGS }}'; [ -n "$args" ] || args='--only rawkeys'
    nix develop --command cargo build -p posh
    nix shell nixpkgs#go --command bash -c 'cd posht && go build -o posht .'
    posh="$PWD/target/debug/posh"
    dir=$(mktemp -d); export POSH_DIR="$dir"
    # Receipt OUTSIDE POSH_DIR so the trap's rm -rf leaves it; posht writes it to
    # the real filesystem, surviving the alt-screen teardown that wipes the
    # on-screen summary.
    receipt="$PWD/.tmp/rawkeys-remote.json"; mkdir -p "$PWD/.tmp"
    fifo=$(mktemp -u); mkfifo "$fifo"
    trap 'rm -f "$fifo"; pkill -f "[p]osh server new" 2>/dev/null || true; rm -rf "$dir"' EXIT
    echo ">> starting loopback roaming server running posht $args" >&2
    # The server runs posht as the session command and double-forks; the CONNECT
    # line comes back on the fifo. POSH_DEBUG_LOG cleared (irrelevant here).
    env -u POSH_DEBUG_LOG "$posh" server new -4 -- \
        "$PWD/posht/posht" $args --json "$receipt" >"$fifo" &
    read -r _ _ port key < <(grep -m1 '^POSH CONNECT ' "$fifo")
    echo ">> connecting client to 127.0.0.1:$port over the roaming transport" >&2
    echo ">> at the Ctrl+^ prompt: palette opens (no hex line) = fixed; a 54;5u" >&2
    echo ">> hex line = the #131 passthrough bug. receipt -> $receipt" >&2
    # NOT exec: control returns so we can print the receipt to the OUTER terminal.
    POSH_KEY="$key" "$posh" client -4 127.0.0.1 "$port" || true
    echo >&2; echo ">> ===== remote rawkeys receipt =====" >&2
    if [ -s "$receipt" ]; then cat "$receipt"; else echo "(no receipt written)" >&2; fi

# Run the kitty-PUSHING capture (scripts/kittycap.sh) as the session command
# over a LOOPBACK roaming pair — the posh#131 decider that posht cannot be
# (posht only QUERIES kitty; kittycap PUSHES `\x1b[>31u`). Proves whether the
# kitty enable reaches YOUR terminal over the transport (Escape should arrive as
# `\x1b[27u`, not bare 1b) and, at the Ctrl-^ prompt, whether the palette opens
# (client intercepted it) or a `54;5u` line reaches the capture (the remote
# escape loop leaked it). Run in a real kitty terminal, outside clown/posh; press
# Ctrl-^, then Escape / Shift+Tab to confirm kitty is live, then q to quit, then
# detach with Ctrl-^ then "." Debug-only; the hermetic gate is build-rust.
#
# run the kitty-pushing capture over a loopback roaming pair
[group("debug")]
debug-verify-remote-kittycap:
    #!/usr/bin/env bash
    set -euo pipefail
    cd '{{ justfile_directory() }}'
    nix develop --command cargo build -q -p posh
    posh="$PWD/target/debug/posh"
    dir=$(mktemp -d); export POSH_DIR="$dir"
    fifo=$(mktemp -u); mkfifo "$fifo"
    trap 'rm -f "$fifo"; pkill -f "[p]osh server new" 2>/dev/null || true; rm -rf "$dir"' EXIT
    echo ">> loopback roaming server running scripts/kittycap.sh" >&2
    env -u POSH_DEBUG_LOG "$posh" server new -4 -- bash "$PWD/scripts/kittycap.sh" >"$fifo" &
    read -r _ _ port key < <(grep -m1 '^POSH CONNECT ' "$fifo")
    echo ">> connecting client to 127.0.0.1:$port — press Ctrl-^ and report the line" >&2
    POSH_KEY="$key" "$posh" client -4 127.0.0.1 "$port" || true

# Verify TERM/COLORTERM forwarding (#51) over a LOCAL loopback server+client
# pair with freshly-built worktree binaries. Runs your $SHELL in the session;
# inside it check `echo $TERM` is non-empty and `git -c color.ui=auto status`
# (or a Charmbracelet TUI) shows color. Detach the client with Ctrl-^ then "."
# Loopback note: the server inherits THIS process's env, so it sees the same
# TERM the recipe runs under — the resolution still proves the spawn_shell
# extra_env path; for the true ssh-strips-TERM case test over a real host.
# Debug-only; the hermetic gate is build-rust.
#
# verify TERM/COLORTERM forwarding over a local loopback pair
[group("debug")]
debug-verify-term:
    #!/usr/bin/env bash
    set -euo pipefail
    cd '{{ justfile_directory() }}'
    nix develop --command cargo build -p posh
    posh=target/debug/posh
    fifo=$(mktemp -u); mkfifo "$fifo"; trap 'rm -f "$fifo"' EXIT
    "$posh" server new -4 >"$fifo" &
    read -r _ _ port key < <(grep -m1 '^POSH CONNECT ' "$fifo")
    echo ">> connecting client to 127.0.0.1:$port — in the session, run: echo \$TERM" >&2
    POSH_KEY="$key" exec "$posh" client -4 127.0.0.1 "$port"

# Verify the escape-to-shell overlay (FDR 0008) over a LOCAL loopback
# server+client pair with freshly-built worktree binaries. Runs your $SHELL in
# the session; cd somewhere, then press Ctrl-^ then the escape key (default 's')
# to drop into a transient shell overlay in that dir — `pwd` should match, and
# `exit` returns you to the live session. CMD overrides the escape command
# (e.g. CMD='sc exec', or CMD=env to dump the overlay's environment); ESCKEY
# remaps the trigger sub-key. The server reads POSH_ESCAPE_CMD and the client
# reads POSH_ESCAPE_KEY; on a loopback pair both inherit this recipe's env.
# Run it in the terminal you want to test; detach with Ctrl-^ then "." .
# Debug-only; the hermetic gate is build-rust.
#
# verify the escape-to-shell overlay over a local loopback pair
[group("debug")]
debug-verify-escape cmd="" esckey="":
    #!/usr/bin/env bash
    set -euo pipefail
    cd '{{ justfile_directory() }}'
    nix develop --command cargo build -p posh
    posh=target/debug/posh
    fifo=$(mktemp -u); mkfifo "$fifo"; trap 'rm -f "$fifo"' EXIT
    export POSH_ESCAPE_CMD='{{ cmd }}'
    export POSH_ESCAPE_KEY='{{ esckey }}'
    "$posh" server new -4 >"$fifo" &
    read -r _ _ port key < <(grep -m1 '^POSH CONNECT ' "$fifo")
    echo ">> connecting client to 127.0.0.1:$port — cd somewhere, then press Ctrl-^ '${POSH_ESCAPE_KEY:-s}'" >&2
    POSH_KEY="$key" exec "$posh" client -4 127.0.0.1 "$port"

# Record an interactive posht session over a chosen transport to a .castx, to
# capture and diff posh's client-side rendering against the ground truth when
# chasing drawing bugs. TRANSPORT is `posh` (posht inside a persistent posh
# roaming session) or `ssh` (plain `ssh -t`, no posh in the loop — the
# reference render). HOST is the remote ([user@]host); extra ARGS go to posht.
# posht is cross-built and scp'd to /tmp/posht-rec on HOST each run; poshterity
# records its launch over the transport (`poshterity record --via`).
# Run it in the terminal you want to test (e.g. kitty); the session is teed
# live AND recorded by poshterity. Quit posht normally to finalize the file.
# Usage: just debug-record-posht posh box   /   just debug-record-posht ssh box
# Then diff the two .castx (e.g. `poshterity` replay/dump). For a
# deterministic, unattended capture pass `--walk`: one alt-screen page per
# static test, each held long enough for posh to sync it, so the captures
# step page by page (`poshterity step <file> --by frame`) and diff per test.
# Debug-only; the hermetic gate is build-rust/build-go.
#
# record an interactive posht session over posh or ssh to a .castx
[group("debug")]
debug-record-posht transport host *ARGS:
    #!/usr/bin/env bash
    set -euo pipefail
    cd '{{ justfile_directory() }}'
    case '{{ transport }}' in
      # posh: record posht inside a persistent posh session (host:posht) — the
      # per-frame mode-sync path where the drawing bugs live.
      posh) via=posh; target='{{ host }}:posht' ;;
      # ssh: plain `ssh -t`, no posh in the loop — the ground-truth render.
      ssh) via=ssh; target='{{ host }}' ;;
      *)
        echo "debug-record-posht: transport must be 'posh' or 'ssh', got '{{ transport }}'" >&2
        exit 64
        ;;
    esac
    # Build the client tools: posh (the roaming transport, used by --via posh)
    # and poshterity (the recorder). target/debug supplies both on PATH.
    nix develop --command cargo build -p posh -p poshterity
    export PATH="$PWD/target/debug:$PATH"
    # Deploy posht to a stable remote path (static Go binary, cross-built for the
    # host's arch). poshterity then records its launch over the transport, so the
    # recorder stays pure — it never touches go/scp itself.
    remote=/tmp/posht-rec
    nix shell nixpkgs#go --command \
      ./posht/run-remote.sh --deploy "$remote" '{{ host }}' >&2
    out="$PWD/posht-{{ transport }}-$(date +%Y%m%dT%H%M%S).castx"
    echo ">> recording posht over '{{ transport }}' on '{{ host }}' -> $out" >&2
    # posht/ssh exiting non-zero (posht's own exit code, or ^C teardown) must
    # NOT fail the recipe — the recording is the artifact. Only a missing/empty
    # output file is a real failure.
    set +e
    poshterity record --out "$out" --via "$via" --host "$target" -- "$remote" {{ ARGS }}
    rc=$?
    set -e
    if [ ! -s "$out" ]; then
      echo ">> recording failed (rc=$rc, no output written)" >&2
      exit "$rc"
    fi
    if [ "$rc" -ne 0 ]; then
      echo ">> note: posht/ssh exited $rc (normal on quit/^C); recording still written" >&2
    fi
    echo ">> wrote recording: $out" >&2
    echo ">> diff a posh vs ssh capture to localize the drawing bug" >&2

# Capture posh's LOCAL-ECHO prediction rendering natively as a posh CLIENT
# VIEWPORT (posh#197: predicted characters briefly appearing BEYOND the cursor,
# then walking back, under the `always` model). poshterity records the viewport
# of a shell run inside a posh roaming session on HOST — the real client-side
# prediction/echo path, so predictions and their walk-back are in the .castx,
# then `step`/`replay` replay it frame-by-frame (the per-frame cursor-vs-content
# ordering the deterministic snapshot tests in client.rs, always_echo_*, cannot
# see — they collapse each frame atomically).
#
# The overshoot is a ROUND-TRIP artifact: a prediction is visible only while it
# is ahead of the server's echo, so a REAL remote HOST (real RTT) is needed. A
# loopback link (~0 RTT) confirms predictions instantly and will NOT show it.
# `always` is the default model now; this pins it + RENDER explicitly so the
# capture is unambiguous. Type into the recorded shell to reproduce, then quit
# it (exit / ^D) to finalize the file.
#
# Usage:   just debug-record-echo <host> [session] [shell] [render]
# Inspect: poshterity step  <file> --by frame --dump vt   (frame by frame)
#          poshterity replay <file>                        (final screen)
#
# capture posh's always-echo viewport over a real posh link to a .castx (posh#197)
[group("debug")]
debug-record-echo host session="echo197" shell="bash" render="lookalike":
    #!/usr/bin/env bash
    set -uo pipefail
    cd '{{ justfile_directory() }}'
    # posh is the roaming transport (--via posh); poshterity is the recorder.
    nix develop --command cargo build -p posh -p poshterity
    export PATH="$PWD/target/debug:$PATH"
    # `always` is the default, but pin model + render so the capture does not
    # depend on the ambient env; the posh CLIENT poshterity spawns inherits these.
    export POSH_PREDICTION_MODEL=always
    export POSH_PREDICTION_RENDER='{{ render }}'
    mkdir -p "$PWD/.tmp"
    out="$PWD/.tmp/echo197-$(date +%Y%m%dT%H%M%S).castx"
    echo ">> recording an always-echo '{{ shell }}' over posh on '{{ host }}' -> $out" >&2
    echo ">> TYPE to reproduce posh#197 (chars past the cursor, then walk back); quit the shell (exit/^D) to finish" >&2
    # A non-zero exit (the shell's own, or ^C/^D teardown) is normal — the
    # recording is the artifact; only a missing/empty file is a real failure.
    set +e
    poshterity record --out "$out" --via posh --host '{{ host }}:{{ session }}' -- '{{ shell }}'
    rc=$?
    set -e
    if [ ! -s "$out" ]; then
      echo ">> recording failed (rc=$rc, no output written)" >&2
      exit "$rc"
    fi
    echo >&2
    echo ">> wrote $out ($(wc -c < "$out") bytes)" >&2
    echo ">> frame-by-frame:   poshterity step '$out' --by frame --dump vt" >&2
    echo ">> final screen:     poshterity replay '$out'" >&2

# --- debug: live-session triage (a wedged roaming session) -----------------
# Read-only diagnostics for a posh session that has stopped updating on a
# remote client. The roaming server (remote/server.rs) owns the PTY directly
# (mosh-server style) and syncs dump_vt frames over encrypted UDP; it has NO
# local session-daemon socket, so triage works from the process table, the
# kernel UDP table, and /proc. None of these recipes mutate anything.

# Snapshot every posh/posh-server process for the current user with its state
# flags (STAT: R/S/D/T, + for foreground), elapsed time, CPU%, and kernel wait
# channel (WCHAN). A wedged server reads as one of: D/U (stuck in an
# uninterruptible syscall), high pcpu (spinning), or S with a poll/recv wchan
# (idle — waiting on a client whose acks never arrive). Pair with
# debug-posh-sockets to map pid<->UDP port, then debug-posh-proc-state <pid>.
# Linux uses the nix-pinned procps ps (etimes/wchan:N); macOS uses the native
# BSD ps (etime/wchan), since /proc-oriented procps rejects those keywords
# there (posh#133). Both branches are read-only.
#
# snapshot every posh process with its state flags and wait channel
[group("debug")]
debug-posh-procs:
    #!/usr/bin/env bash
    set -euo pipefail
    if [ "$(uname -s)" = Darwin ]; then
      # BSD ps: `etime` (not etimes), `wchan` (no :width), `command` (not args).
      out="$(ps -o pid,ppid,stat,etime,pcpu,wchan,command -u "$(id -u)")"
    else
      out="$(nix shell nixpkgs#procps --command \
        ps -o pid,ppid,stat,etimes,pcpu,wchan:24,args -u "$(id -u)")"
    fi
    # Header line via parameter expansion, not `| head` — a closed head pipe
    # trips SIGPIPE under `set -o pipefail` and aborts the recipe (exit 141).
    printf '%s\n' "${out%%$'\n'*}"
    # Filter ps output captured BEFORE this grep ran, so the grep/nix helpers
    # aren't in the snapshot. Drop our own recipe line defensively.
    echo "$out" | grep -i posh | grep -v -e 'debug-posh' -e 'grep -i' \
      || echo "(no posh processes for uid $(id -u))"

# Probe session confinement (the spinclass FDR 0034 scope question) in a
# THROWAWAY session under its own POSH_DIR — never the operator's live one.
# From a tty-less, setsid'd, stdin-closed process of the same uid it (1) writes
# to the session over the session socket with `posh run` and checks the
# command ran in the shell (writable-attach), (2) reports the session
# socket's and the pty slave's owner/mode, and (3) tries a direct write to the
# pty slave. Exit 0 and "WRITABLE ATTACH: yes" means same-uid input is
# accepted; a confined build must answer "no" to (1). `posh` overridable.
# With confined=1 (FDR 0022) the session is started with POSH_CONFINE=1 and the
# "agent" step runs in a transient `systemd-run --user --scope` unit, whose
# cgroup (under app.slice) the daemon is told to deny; expect "no" and a
# nonzero confine_refused in the status line. Use a posh built from the
# worktree (target/debug/posh) — an older installed posh predates the switch.
#
# probe whether a tty-less same-uid process can write to a posh session
[group("debug")]
debug-confinement-probe posh="posh" confined="0":
    #!/usr/bin/env bash
    set -euo pipefail
    # Short dir under the runtime dir: a unix socket path must fit in SUN_LEN.
    d=$(mktemp -d -p "${XDG_RUNTIME_DIR:-/tmp}" pc.XXXXXX); trap 'POSH_DIR="$d" {{ posh }} kill probe >/dev/null 2>&1 || true; rm -rf "$d"' EXIT
    export POSH_DIR="$d"
    agent=(setsid --wait)
    if [ "{{ confined }}" = 1 ]; then
      export POSH_CONFINE=1
      export POSH_CONFINE_DENY_CGROUP="/user.slice/user-$(id -u).slice/user@$(id -u).service/app.slice"
      agent=(systemd-run --user --scope --quiet --collect --)
    fi
    {{ posh }} start --detach probe -- sh -c 'echo $$ >'"$d"'/shell.pid; exec sh' >/dev/null
    for _ in $(seq 50); do [ -s "$d/shell.pid" ] && break; sleep 0.1; done
    sp=$(cat "$d/shell.pid")
    echo "== socket dir / session socket =="
    ls -ld "$d" "$d"/*/ 2>/dev/null; find "$d" -type s -exec ls -l {} +
    echo "== pty slave of the session shell =="
    pty=$(readlink "/proc/$sp/fd/0"); echo "$pty"; ls -l "$pty"
    echo "== (1) tty-less posh run =="
    "${agent[@]}" sh -c "{{ posh }} run probe -- 'touch $d/MARK-run' </dev/null >/dev/null 2>&1" || true
    for _ in $(seq 30); do [ -e "$d/MARK-run" ] && break; sleep 0.1; done
    [ -e "$d/MARK-run" ] && echo "WRITABLE ATTACH: yes (posh run reached the pty)" || echo "WRITABLE ATTACH: no"
    echo "== session status =="
    {{ posh }} status probe | head -1 || true
    grep -h 'attach refused' "$d"/default/probe.log || echo "(no 'attach refused' in the daemon log)"
    echo "== (3) direct write to the pty slave =="
    ( printf 'touch %s/MARK-slave\n' "$d" > "$pty" ) 2>&1 && echo "slave write: opened+wrote (display-side spoof; input goes to terminal master, not the shell)" || echo "slave write: refused"

# Map posh sockets to pids: the mosh-style UDP transport listeners (one live
# server per remote client) and any local session-daemon unix sockets. Then
# list the socket-dir candidates (POSH_DIR | XDG_RUNTIME_DIR/posh/<group> |
# {TMPDIR,/tmp}/posh-<uid>) with the daemon .log files. The ss view is
# env-independent (it reads the kernel); the dir listing reflects THIS shell's
# env, which may differ from the daemons'. Read-only; pair with debug-posh-procs.
#
# map posh sockets to pids and list the socket-dir candidates
[group("debug")]
debug-posh-sockets:
    #!/usr/bin/env bash
    set -euo pipefail
    uid="$(id -u)"
    if [ "$(uname -s)" = Darwin ]; then
      # No `ss` / no /proc on macOS: lsof lists the UDP transport sockets and
      # unix session-daemon sockets a posh pid holds, with the owning pid
      # (posh#133). `-nP` skips DNS/port-name lookups; grep to posh commands.
      echo "== lsof (UDP + unix, posh only) =="
      lsof -nP -a -u "$uid" -i UDP 2>/dev/null | grep -i posh \
        || echo "(no posh UDP sockets)"
      lsof -nP -a -u "$uid" -U 2>/dev/null | grep -i posh \
        || echo "(no posh unix sockets)"
    else
      echo "== ss -nap (udp + unix, posh only) =="
      nix shell nixpkgs#iproute2 --command ss -nap 2>/dev/null \
        | grep -i posh || echo "(no posh sockets)"
    fi
    echo
    echo "== socket-dir candidates =="
    for base in \
      "${POSH_DIR:-}" \
      "${XDG_RUNTIME_DIR:-/run/user/$uid}/posh" \
      "${TMPDIR:-}/posh-$uid" \
      "/tmp/posh-$uid"; do
      [ -n "$base" ] && [ -d "$base" ] || continue
      echo "-- $base"
      # BSD find has no -printf; `ls -lRA` is portable enough for a dir listing
      # with mode/owner/size/mtime. (Linux keeps its richer -printf view.)
      if [ "$(uname -s)" = Darwin ]; then
        find "$base" -maxdepth 2 -exec ls -ld {} + 2>/dev/null | sort -k9
      else
        find "$base" -maxdepth 2 \
          -printf '%M %u %TY-%Tm-%Td %TH:%TM %s %p\n' 2>/dev/null | sort -k6
      fi
    done

# Which agent does a shell ACTUALLY reach? posh#161 triage: the session shell's
# SSH_AUTH_SOCK is usually a rendezvous symlink (the eng fish login hook's
# ~/.local/state/ssh/ssh_client-agent.sock) that may point at posh's stable
# agent/sock OR at a bootstrap ssh's sshd-forwarded socket — and `test -S`
# passes for a dead socket file, so the symlink can look "live" while nothing
# answers. This walks the chain hop by hop (readlink), probes each hop with a
# bounded `ssh-add -l` (0 = keys, 1 = agent but no keys, 2 = no agent), and
# maps the unix listeners under agent/ and ~/.ssh/agent to their pids. `target`
# is a pid (read THAT process's SSH_AUTH_SOCK from /proc — e.g. a session
# shell's), a socket path (probe that chain directly — e.g. posh's stable
# `agent/sock`), or empty for this shell's own SSH_AUTH_SOCK.
#
# resolve and probe a shell's / pid's / path's SSH_AUTH_SOCK chain hop by hop
[group("debug")]
debug-posh-agent-resolve target="" samples="3" bound="10":
    #!/usr/bin/env bash
    set -uo pipefail
    sock="${SSH_AUTH_SOCK:-}"
    case "{{ target }}" in
      "") echo "this shell: SSH_AUTH_SOCK=${sock:-(unset)}" ;;
      /*) sock="{{ target }}"; echo "path: $sock" ;;
      *)
        # An unreadable environ (no /proc on macOS, a foreign-uid or dead
        # pid) must not read as "this shell has no agent".
        # macOS gap (posh#214): the pid form needs `ps eww -p <pid>` or libproc
        # `KERN_PROCARGS2`; today it errors there.
        if [ ! -r "/proc/{{ target }}/environ" ]; then
          echo "pid {{ target }}: /proc/{{ target }}/environ is not readable (no /proc, dead pid, or another uid)"
          exit 1
        fi
        sock="$(tr '\0' '\n' </proc/{{ target }}/environ | sed -n 's/^SSH_AUTH_SOCK=//p')"
        echo "pid {{ target }}: SSH_AUTH_SOCK=${sock:-(unset)}" ;;
    esac
    # Portable bound + timer: macOS has no `timeout` (coreutils' gtimeout)
    # and no `date %N`; bash 5's EPOCHREALTIME covers both platforms.
    bound_cmd="$(command -v timeout || command -v gtimeout || true)"
    [ -n "$bound_cmd" ] || echo "(no timeout/gtimeout on PATH: probes run unbounded)"
    now_ms() { printf '%s' "${EPOCHREALTIME/./}" | cut -c1-13; }
    probe() {
      # `ssh-add -l` exit code: 0 keys listed, 1 agent reachable but empty,
      # 2 cannot contact the agent; 124 = the bound tripped (an agent that
      # LISTENS but never answers — the half-dead forwarded-socket shape).
      # Timed, and repeated `samples` times, because the failure is
      # intermittent: one OK proves nothing about the next request — but
      # one timeout already IS the verdict, so stop there.
      for _ in $(seq "{{ samples }}"); do
        t0=$(now_ms)
        out="$(SSH_AUTH_SOCK="$1" ${bound_cmd:+"$bound_cmd" "{{ bound }}"} ssh-add -l 2>&1)"; rc=$?
        ms=$(( $(now_ms) - t0 ))
        if [ "$rc" -eq 0 ]; then
          echo "    probe: OK ($(grep -c . <<<"$out") key(s)) ${ms}ms"
        else
          echo "    probe: rc=$rc ${ms}ms ${out:+($out)}"
          [ "$rc" -eq 124 ] && break
        fi
      done
    }
    hop="$sock"; n=0
    while [ -n "$hop" ] && [ "$n" -lt 8 ]; do
      n=$((n + 1))
      if [ -L "$hop" ]; then
        tgt="$(readlink "$hop")"
        case "$tgt" in /*) ;; *) tgt="$(dirname "$hop")/$tgt" ;; esac
        if [ -e "$hop" ]; then
          echo "  [$n] $hop -> $tgt (symlink)"
        else
          echo "  [$n] $hop -> $tgt (DANGLING symlink: ENOENT on connect)"
        fi
        hop="$tgt"
      elif [ -S "$hop" ]; then
        echo "  [$n] $hop (socket file)"
        probe "$hop"
        break
      elif [ -e "$hop" ]; then
        echo "  [$n] $hop (exists but is not a socket)"
        break
      else
        echo "  [$n] $hop (missing)"
        break
      fi
    done
    echo
    echo "== unix listeners backing agent sockets (kernel view) =="
    # Same filter on both platforms; `ss` from PATH when present (the
    # nixpkgs fallback costs an eval per run). `posh(-<uid>)?/agent` covers
    # every resolve_socket_base arm (XDG `posh/`, TMPDIR//tmp `posh-<uid>/`).
    filter='posh(-[0-9]+)?/agent|/\.ssh/agent|ssh_client-agent|piggy'
    if [ "$(uname -s)" = Darwin ]; then
      lsof -nP -a -u "$(id -u)" -U 2>/dev/null | grep -E "$filter" \
        || echo "(no matching listeners)"
    elif command -v ss >/dev/null 2>&1; then
      ss -xlp 2>/dev/null | grep -E "$filter" || echo "(no matching listeners)"
    else
      nix shell nixpkgs#iproute2 --command ss -xlp 2>/dev/null \
        | grep -E "$filter" || echo "(no matching listeners)"
    fi
    echo
    echo "== socket files (a file with NO listener above is a dead leftover) =="
    # Every resolve_socket_base candidate (the debug-posh-sockets list), not
    # just the XDG arm — a host without XDG_RUNTIME_DIR lives under
    # $TMPDIR/posh-<uid> or /tmp/posh-<uid>.
    uid="$(id -u)"
    for d in "$HOME/.ssh/agent" \
      "${POSH_DIR:+$POSH_DIR/agent}" \
      "${XDG_RUNTIME_DIR:+$XDG_RUNTIME_DIR/posh/agent}" \
      "${TMPDIR:+$TMPDIR/posh-$uid/agent}" \
      "/tmp/posh-$uid/agent"; do
      [ -n "$d" ] && [ -d "$d" ] || continue
      echo "-- $d"
      # GNU ls gives full timestamps; BSD ls (macOS) falls back to -T.
      ls -la --time-style=full-iso "$d" 2>/dev/null || ls -laT "$d" 2>/dev/null || true
    done

# Deep read-only state for ONE posh pid (from debug-posh-procs): its wait
# channel + stack (blocked in which syscall?), state, and fd table (which UDP
# socket + which PTY master it holds). This is how you localize *where* a wedged
# roaming server is stuck. Linux reads /proc (kernel wchan/stack, ctxt-switch
# counters, Sig* masks); macOS uses ps + lsof + `sample` (posh#133). macOS has
# no readable KERNEL stack and BSD ps exposes no ctxt-switch/Sig* counters, so
# those are approximated (userspace `sample`) or omitted — noted inline.
#
# dump deep read-only state for ONE posh pid
[group("debug")]
debug-posh-proc-state pid:
    #!/usr/bin/env bash
    set -euo pipefail
    p='{{ pid }}'
    if [ "$(uname -s)" = Darwin ]; then
      kill -0 "$p" 2>/dev/null || { echo "no such pid: $p" >&2; exit 1; }
      echo "== cmdline =="; ps -o command= -p "$p"
      # BSD ps: wchan = kernel wait channel; state (STAT); rss in KiB.
      echo "== wchan / state / rss =="; ps -o wchan=,state=,rss= -p "$p"
      # No /proc/$p/stack on macOS: `sample` captures a USERSPACE call-stack
      # profile (not the kernel syscall stack Linux shows), which still localizes
      # a spin. 1s sample; needs no privileges for your own process.
      echo "== sample (1s userspace stacks) =="
      sample "$p" 1 2>/dev/null | sed -n '1,40p' || echo "(sample failed)"
      # BSD ps exposes no voluntary/nonvoluntary ctxt-switch counters or Sig*
      # masks; use debug-posh-proc-sample for the CPU-time liveness probe instead.
      echo "== fds (sockets, ptys, pipes) =="
      lsof -nP -p "$p" 2>/dev/null || echo "(lsof failed)"
    else
      [ -d "/proc/$p" ] || { echo "no such pid: $p" >&2; exit 1; }
      echo "== cmdline =="; tr '\0' ' ' < "/proc/$p/cmdline" 2>/dev/null; echo
      echo "== wchan =="; cat "/proc/$p/wchan" 2>/dev/null; echo
      echo "== stack =="; cat "/proc/$p/stack" 2>/dev/null || echo "(stack unreadable)"
      echo "== status =="
      grep -E '^(State|Threads|VmRSS|voluntary_ctxt_switches|nonvoluntary_ctxt_switches|SigQ|SigPnd|SigBlk):' \
        "/proc/$p/status" 2>/dev/null || true
      echo "== fds (sockets, ptys, pipes) =="
      ls -l "/proc/$p/fd" 2>/dev/null || echo "(fd dir unreadable)"
    fi

# Liveness probe for ONE posh pid: is its poll loop still cycling, or frozen?
# Samples twice across SECS (default 3s) and prints the delta. A live-but-idle
# roaming server still wakes on its heartbeat/poll timeout, so a nonzero delta
# means the event loop is alive (the wedge is then on the network/peer side —
# acks not arriving, peer forgotten, sends stopped); a zero delta with a
# sleeping state means genuinely parked (nothing to do — no PTY output, no
# datagrams). Linux uses the ctxt-switch counters (/proc/$p/status); macOS has
# no such counter in ps, so it uses the CPU-TIME delta + WCHAN change as the
# liveness signal instead (a cycling loop burns a little CPU / changes wait
# channel each wakeup; posh#133). Also lists child processes (the session
# shell): a live child confirms the session is intact. Read-only.
# Usage: just debug-posh-proc-sample 12345 [secs]
#
# probe whether ONE posh pid's event loop is still cycling
[group("debug")]
debug-posh-proc-sample pid secs="3":
    #!/usr/bin/env bash
    set -euo pipefail
    p='{{ pid }}'
    if [ "$(uname -s)" = Darwin ]; then
      kill -0 "$p" 2>/dev/null || { echo "no such pid: $p" >&2; exit 1; }
      # BSD ps: cputime (accumulated CPU time) + wchan. A cycling poll loop
      # advances cputime and/or flips wchan between wakeups; a parked one holds
      # both steady. cputime string compare is enough (we only need changed/not).
      t0="$(ps -o cputime= -p "$p" | tr -d ' ')"; w0="$(ps -o wchan= -p "$p" | tr -d ' ')"
      sleep '{{ secs }}'
      t1="$(ps -o cputime= -p "$p" | tr -d ' ')"; w1="$(ps -o wchan= -p "$p" | tr -d ' ')"
      st="$(ps -o state= -p "$p" | tr -d ' ')"
      echo "pid $p  State=$st"
      echo "  cputime: $t0 -> $t1"
      echo "  wchan:   $w0 -> $w1"
      if [ "$t0" != "$t1" ] || [ "$w0" != "$w1" ]; then
        echo "  => event loop ALIVE (CPU advanced / wchan moved); wedge is peer/network-side"
      else
        echo "  => parked: no CPU progress or wchan change in {{ secs }}s (idle, or stuck)"
      fi
      echo "== child processes (session shell) =="
      # BSD ps has no --ppid; pgrep -P is the correct ppid filter. Feed the
      # child pids back through ps for state/time/command (a substring match on
      # the full listing would spuriously match the pid anywhere in argv).
      kids="$(pgrep -P "$p" 2>/dev/null || true)"
      if [ -n "$kids" ]; then
        # shellcheck disable=SC2086
        ps -o pid=,state=,time=,command= -p $(echo "$kids" | tr '\n' ',')
      else
        echo "(no children — shell may have exited)"
      fi
    else
      [ -d "/proc/$p" ] || { echo "no such pid: $p" >&2; exit 1; }
      read_vol() { awk -F'\t' '/^voluntary_ctxt_switches:/{print $2}' "/proc/$p/status"; }
      read_nonvol() { awk -F'\t' '/^nonvoluntary_ctxt_switches:/{print $2}' "/proc/$p/status"; }
      v0="$(read_vol)"; n0="$(read_nonvol)"; w0="$(cat /proc/$p/wchan)"
      sleep '{{ secs }}'
      v1="$(read_vol)"; n1="$(read_nonvol)"; w1="$(cat /proc/$p/wchan)"
      st="$(awk -F'\t' '/^State:/{print $2}' /proc/$p/status)"
      echo "pid $p  State=$st"
      echo "  voluntary_ctxt_switches:    $v0 -> $v1   (delta $((v1 - v0)) over {{ secs }}s)"
      echo "  nonvoluntary_ctxt_switches: $n0 -> $n1   (delta $((n1 - n0)))"
      echo "  wchan: $w0 -> $w1"
      if [ "$((v1 - v0))" -gt 0 ]; then
        echo "  => event loop ALIVE (waking on heartbeat/poll); wedge is peer/network-side"
      else
        echo "  => parked: no wakeups in {{ secs }}s (idle, or genuinely stuck)"
      fi
      echo "== child processes (session shell) =="
      nix shell nixpkgs#procps --command ps --ppid "$p" -o pid,stat,etimes,wchan:20,args \
        || echo "(no children — shell may have exited)"
    fi

# Trigger a one-shot SIGUSR2 transport-state dump from a running roaming posh
# server OR client (pid from debug-posh-procs) and print the new line. The
# process appends a snapshot of its live transport state — peer address,
# last-heard/last-send ages, acked-vs-current frame — to $POSH_DEBUG_LOG if it
# was set, else <runtime>/posh/posh-<role>-<pid>.log. Own process, no sudo. This
# is the on-demand introspection a wedged session needs (remote/diag.rs; see the
# SIGNALS section of posh-server(1)/posh-client(1)). Usage: just debug-posh-dump 12345
#
# trigger a SIGUSR2 transport-state dump and print the new line
[group("debug")]
debug-posh-dump pid:
    #!/usr/bin/env bash
    set -euo pipefail
    pid='{{ pid }}'
    # kill -0 is the portable pid-existence check (no /proc on macOS; posh#133).
    kill -0 "$pid" 2>/dev/null || { echo "no such pid: $pid" >&2; exit 1; }
    kill -USR2 "$pid"
    sleep 0.3
    uid="$(id -u)"
    # Default-on logging (#83) writes the per-pid sink under the LOG dir (the
    # SIGUSR2 dump reuses it), no longer only the socket-dir. Search the same
    # precedence as session::resolve_log_base, then the socket-dir (the dump's
    # own fallback), then an explicit POSH_DEBUG_LOG. A pid's sink is exactly one.
    dirs=(
      ${POSH_LOG_DIR:+"$POSH_LOG_DIR"}
      ${XDG_LOG_HOME:+"$XDG_LOG_HOME/posh"}
      ${XDG_STATE_HOME:+"$XDG_STATE_HOME/posh/log"}
      "${POSH_DIR:-${XDG_RUNTIME_DIR:-/run/user/$uid}/posh}"
    )
    f=""
    for d in "${dirs[@]}"; do
      [ -d "$d" ] || continue
      cand="$(ls -t "$d"/posh-*-"$pid".log 2>/dev/null | head -n1 || true)"
      [ -n "$cand" ] && { f="$cand"; break; }
    done
    if [ -z "${f:-}" ] && [ -n "${POSH_DEBUG_LOG:-}" ] && [ -f "${POSH_DEBUG_LOG}" ]; then
      f="${POSH_DEBUG_LOG}"
    fi
    if [ -z "${f:-}" ] || [ ! -f "$f" ]; then
      echo "no dump file for pid $pid (searched: ${dirs[*]}; POSH_DEBUG_LOG=${POSH_DEBUG_LOG:-unset})" >&2
      exit 1
    fi
    echo ">> $f"
    tail -n1 "$f"

# macOS ONLY: search the kernel/system log for what killed a posh daemon that
# vanished with no clean-shutdown line. A signal/OOM death logs NOTHING in the
# posh log (every internal exit path logs first), so the evidence lives in the
# unified log: jetsam (memory-pressure) kills, low-swap warnings, and explicit
# terminations of posh/clown. Read-only, no sudo (own-uid process events).
# BOUND the scan tightly with a START..END window — `log show` scans the WHOLE
# window across all subsystems before filtering, so `--last 4h` is
# pathologically slow (it will time out); a ~15min window around a known death
# time is the paved path. WINDOW is one arg 'START..END' (the MCP recipe runner
# passes a single positional arg, so the two times are joined with '..' and
# split here). Times are `log show` format ('YYYY-MM-DD HH:MM:SS', local).
# Usage: just debug-posh-killlog '2026-07-08 17:05:00..2026-07-08 17:20:00'
#
# search the macOS system log for what killed a posh daemon
[group("debug")]
debug-posh-killlog window:
    #!/usr/bin/env bash
    set -euo pipefail
    if [ "$(uname -s)" != Darwin ]; then
      echo "macOS-only: on Linux use dmesg / journalctl -k for OOM-killer records" >&2
      exit 2
    fi
    window='{{ window }}'
    start="${window%%..*}"; end="${window##*..}"
    if [ "$start" = "$window" ] || [ -z "$end" ]; then
      echo "window must be 'START..END' (e.g. '2026-07-08 17:05:00..2026-07-08 17:20:00')" >&2
      exit 2
    fi
    echo "== jetsam / memory-pressure kills ($start .. $end) =="
    # jetsam is the macOS memory-pressure killer; it names the victim process
    # and pid. This is the record that confirms an OOM death.
    log show --start "$start" --end "$end" --style compact \
      --predicate 'eventMessage CONTAINS[c] "jetsam" OR eventMessage CONTAINS[c] "memorystatus" OR eventMessage CONTAINS[c] "lowswap"' \
      2>/dev/null | grep -iE 'posh|clown|jetsam|kill|memorystatus' || echo "(no jetsam/memory-pressure records)"
    echo
    echo "== termination / signal records mentioning posh or clown =="
    log show --start "$start" --end "$end" --style compact \
      --predicate '(eventMessage CONTAINS[c] "posh" OR eventMessage CONTAINS[c] "clown") AND (eventMessage CONTAINS[c] "kill" OR eventMessage CONTAINS[c] "signal" OR eventMessage CONTAINS[c] "exit" OR eventMessage CONTAINS[c] "terminat")' \
      2>/dev/null || echo "(no matching termination records)"

# Verify the DEPLOYED posh daemon installs the signal instrumentation (posh#136):
# spawn a throwaway detached daemon on the profile binary (NOT the worktree
# build — this checks what is actually deployed), send it the given SIGNAL, and
# confirm its log names the signal ("SIGHUP received, shutting down gracefully")
# instead of dying silently under the default disposition. A PASS proves the
# handler is live in a running daemon; a silent death (no named line) means the
# running binary predates the fix or the handler is not wired. Isolated POSH_DIR,
# cleaned on exit. Usage: just debug-posh-verify-signal [HUP|INT|TERM]
#
# verify the DEPLOYED posh daemon's signal instrumentation
[group("debug")]
debug-posh-verify-signal signal="HUP":
    #!/usr/bin/env bash
    set -euo pipefail
    posh="$(command -v posh)"
    echo ">> deployed binary: $posh ($($posh version))" >&2
    dir="$(mktemp -d /tmp/posh-verifysig-XXXXXX)"
    name="vsig"
    trap 'POSH_DIR=$dir "$posh" kill "$name" 2>/dev/null || true; rm -rf "$dir"' EXIT
    export POSH_DIR=$dir
    # Detached daemon running a long sleep so the shell never exits on its own —
    # the ONLY way this daemon leaves its loop is the signal we send.
    "$posh" attach --detach "$name" -- sleep 60 >/dev/null
    log="$dir/default/$name.log"
    # Wait for the daemon to come up and log its start line.
    for _ in $(seq 1 50); do [ -s "$log" ] && break; sleep 0.1; done
    # The `daemon started ... pid=N` line logs the SHELL CHILD pid (child.pid),
    # not the daemon itself. The daemon is that child's PARENT — resolve it via
    # ps, or we'd signal the sleep and trip the `shell exited` path instead of
    # the signal handler we are trying to verify.
    shell_pid="$(awk -F'pid=' '/daemon started/{print $2; exit}' "$log" 2>/dev/null | tr -d ' ' || true)"
    if [ -z "${shell_pid:-}" ]; then echo "FAIL: daemon never logged a start line" >&2; exit 1; fi
    daemon_pid="$(ps -o ppid= -p "$shell_pid" 2>/dev/null | tr -d ' ' || true)"
    if [ -z "${daemon_pid:-}" ]; then echo "FAIL: could not resolve daemon (parent of shell $shell_pid)" >&2; exit 1; fi
    echo ">> shell pid=$shell_pid, daemon pid=$daemon_pid; sending SIG{{ signal }} to daemon" >&2
    kill -{{ signal }} "$daemon_pid"
    # Give the loop a beat to notice the flag and write the teardown lines.
    for _ in $(seq 1 50); do grep -q 'shutting down daemon' "$log" 2>/dev/null && break; sleep 0.1; done
    echo "== daemon log ==" >&2
    cat "$log" >&2
    if grep -q "SIG{{ signal }} received, shutting down gracefully" "$log"; then
      echo ">> PASS: daemon named the signal (instrumentation is live)" >&2
    else
      echo ">> FAIL: no named-signal line — running binary predates posh#136 or handler not wired" >&2
      exit 1
    fi

# Fetch a remote roaming server's posh-server log to this host for correlation
# with a client wedge. With `pid=` (read off the client's `srv=(pid=…)`), fetch
# that EXACT server; without it, the newest. The remote logs to its
# XDG_RUNTIME_DIR/posh or ~/.local/log/posh. Part of the #83 instrumented setup.
#
# fetch a remote roaming server's log to this host
[group("debug")]
debug-posh-fetch-server host="posh-remote" pid="" dest="/tmp/posh-remote-server.log":
    #!/usr/bin/env bash
    set -euo pipefail
    # Remote login shell is fish (no bash ${VAR:-default}); resolve the uid, then
    # use find (no glob-abort). `\$HOME` defers to the remote's home; $uid is
    # expanded locally.
    uid="$(ssh {{ host }} id -u)"
    if [ -n "{{ pid }}" ]; then
      src="$(ssh {{ host }} "find /run/user/$uid/posh \$HOME/.local/log/posh -maxdepth 1 -name 'posh-server-{{ pid }}.log' 2>/dev/null | head -1")"
    else
      src="$(ssh {{ host }} "find /run/user/$uid/posh \$HOME/.local/log/posh -maxdepth 1 -name 'posh-server-*.log' -printf '%T@ %p\n' 2>/dev/null | sort -rn | head -1 | cut -d' ' -f2-")"
    fi
    [ -n "$src" ] || { echo "no posh-server log on {{ host }} (pid='{{ pid }}')" >&2; exit 1; }
    echo ">> {{ host }}:$src -> {{ dest }}"
    scp -q {{ host }}:"$src" "{{ dest }}"
    ls -l "{{ dest }}"

# Read-only sweep of a remote host's posh state after a crash/wedge: the process
# table, the socket-dir layout, and the tail of every posh log under the
# remote's XDG_RUNTIME_DIR/posh (session daemons, mux peers, roaming servers),
# with any panic lines called out first. Ad-hoc triage lane for the
# POSH_MUX_SESSIONS escape-sequence crash investigation.
#
# sweep a remote host's posh processes + logs for crash evidence
[group("debug")]
debug-posh-remote-triage host="posh-remote":
    #!/usr/bin/env bash
    set -euo pipefail
    # The remote login shell may be fish; run the whole sweep under a remote
    # bash -s so the loops parse.
    ssh {{ host }} bash -s <<'EOF'
    set -uo pipefail
    dir="/run/user/$(id -u)/posh"
    echo "== posh processes =="
    pgrep -af posh || echo '(none)'
    echo
    echo "== $dir layout (mtime-sorted) =="
    find "$dir" -printf '%T@ %M %s %p\n' 2>/dev/null | sort -rn | head -40 | cut -d' ' -f2-
    echo
    echo "== panic lines across every log =="
    found=0
    while read -r f; do found=1; echo "--- $f"; grep -a 'panic' "$f"; done \
      < <(grep -la 'panic' -r "$dir" --include='*.log' 2>/dev/null)
    [ "$found" = 1 ] || echo '(none)'
    echo
    echo "== recent crash artifacts (coredumpctl / user journal) =="
    coredumpctl list --no-pager --since '2 days ago' 2>/dev/null | grep -iE 'posh|TIME' || echo '(no posh coredumps)'
    journalctl --user --no-pager --since '2 days ago' 2>/dev/null | grep -iE 'posh.*(segfault|killed|oom|panic)|oom.*posh' | tail -20 || true
    echo
    echo "== system journal (oom-killer / segfaults; may need journal-group perms) =="
    journalctl --no-pager --since '3 days ago' 2>/dev/null | grep -iE 'segfault.*posh|posh.*segfault|oom-kill|out of memory' | tail -20 \
      || echo '(system journal unreadable or empty)'
    echo
    echo "== tail of each session/mux log (newest first, skipping client/server transport logs) =="
    while read -r f; do echo "--- $f"; tail -25 "$f"; echo; done \
      < <(find "$dir" -name '*.log' -not -name 'posh-client-*' -not -name 'posh-server-*' -printf '%T@ %p\n' 2>/dev/null | sort -rn | cut -d' ' -f2-)
    exit 0
    EOF

# Tail one file under the remote host's XDG_RUNTIME_DIR/posh (or any absolute
# path), with its mtime. Companion to debug-posh-remote-triage for pulling the
# specific logs it surfaces (session daemon, mux peer, roaming server, client
# sinks).
#
# tail one remote posh log by name
[group("debug")]
debug-posh-remote-tail host file lines="40":
    #!/usr/bin/env bash
    set -euo pipefail
    ssh {{ host }} bash -s <<'EOF'
    set -euo pipefail
    f="{{ file }}"
    [[ "$f" = /* ]] || f="/run/user/$(id -u)/posh/$f"
    ls -l --time-style=full-iso "$f"
    tail -{{ lines }} "$f"
    EOF

# The POSH_MUX_SESSIONS repro driver (investigating the sc-list/vim
# hang-then-dead-server report): start an instrumented `posh <host>:<session>`
# mux attach inside a detached tmux session, so triggers can be typed with
# send-keys and the screen inspected with capture-pane, all headless. One
# POSH_DEBUG_LOG path lights up every party (client + local mux daemon here,
# agent peer + roaming server on the remote — the var rides the bootstrap);
# an isolated POSH_DIR keeps the repro's mux daemon and sockets away from the
# operator's real ones. The pane survives client exit so the exit code and
# final screen are readable.
#
# start an instrumented mux-session attach in a detached tmux pane
[group("debug")]
debug-posh-mux-repro-start host="posh-remote" session="muxrepro" posh_bin="" server_cmd="":
    #!/usr/bin/env bash
    set -euo pipefail
    dir="{{ justfile_directory() }}/.tmp/muxrepro"
    # The isolated socket base must be SHORT (sockaddr_un SUN_LEN caps unix
    # socket paths at ~107 bytes) — a worktree-nested dir is too long, so it
    # lives under XDG_RUNTIME_DIR; everything else stays in the worktree.
    poshdir="${XDG_RUNTIME_DIR:-/tmp}/posh-muxrepro"
    mkdir -p "$dir" "$poshdir"
    chmod 700 "$poshdir"
    tmux kill-session -t posh-muxrepro 2>/dev/null || true
    rm -f /tmp/posh-muxrepro.log
    # Default: the deployed binaries on both ends. Pass posh_bin (a local
    # client binary) + server_cmd (a remote posh-server path, e.g. from
    # debug-posh-copy-server) to drive a locally-built fix end-to-end.
    bin="{{ posh_bin }}"; [ -n "$bin" ] || bin="$HOME/.nix-profile/bin/posh"
    echo "== local posh: $("$bin" version 2>&1)"
    echo "== remote posh: $(ssh {{ host }} posh version 2>&1)"
    echo "== POSH_SERVER_CMD: '{{ server_cmd }}' (empty = remote PATH)"
    tmux new-session -d -s posh-muxrepro -x 120 -y 32 \
      "env POSH_MUX=1 POSH_MUX_SESSIONS=1 POSH_DEBUG_LOG=/tmp/posh-muxrepro.log POSH_DIR=$poshdir \
        POSH_SERVER_CMD='{{ server_cmd }}' \
        $bin '{{ host }}:{{ session }}' 2>$dir/client-stderr.log; \
        echo \"posh exited: \$?\"; sleep 3600"
    echo "started tmux session posh-muxrepro -> {{ host }}:{{ session }}"

# send keys into the mux-repro pane (tmux send-keys syntax, e.g. 'q' or Enter)
[group("debug")]
debug-posh-mux-repro-keys *keys:
    tmux send-keys -t posh-muxrepro {{ keys }}

# open a SECOND instrumented attach as another window of the repro tmux
# session, riding the SAME mux daemon/connection (same POSH_DIR): the fresh
# channel isolates a per-channel wedge from a whole-connection one. Inspect
# with `tmux capture-pane -p -t posh-muxrepro:1`.
[group("debug")]
debug-posh-mux-repro-second host="posh-remote" session="muxrepro2" posh_bin="":
    #!/usr/bin/env bash
    set -euo pipefail
    dir="{{ justfile_directory() }}/.tmp/muxrepro"
    poshdir="${XDG_RUNTIME_DIR:-/tmp}/posh-muxrepro"
    # Same posh_bin override as -start: when verifying a built binary, BOTH
    # clients must run it or the second channel silently exercises the
    # deployed build.
    bin="{{ posh_bin }}"; [ -n "$bin" ] || bin="$HOME/.nix-profile/bin/posh"
    tmux new-window -t posh-muxrepro \
      "env POSH_MUX=1 POSH_MUX_SESSIONS=1 POSH_DEBUG_LOG=/tmp/posh-muxrepro2.log POSH_DIR=$poshdir \
        $bin '{{ host }}:{{ session }}' 2>$dir/client2-stderr.log; \
        echo \"posh exited: \$?\"; sleep 3600"
    echo "second attach -> {{ host }}:{{ session }} (window :1)"

# capture the second attach's pane + its stderr/log tails
[group("debug")]
debug-posh-mux-repro-capture2:
    #!/usr/bin/env bash
    set -uo pipefail
    dir="{{ justfile_directory() }}/.tmp/muxrepro"
    echo "== pane :1 =="
    tmux capture-pane -p -t posh-muxrepro:1 || echo '(no window 1)'
    echo
    echo "== client2 stderr =="
    tail -5 "$dir/client2-stderr.log" 2>/dev/null || true
    echo
    echo "== client2 POSH_DEBUG_LOG tail =="
    tail -4 /tmp/posh-muxrepro2.log 2>/dev/null || echo '(no log yet)'
    exit 0

# snapshot the mux-repro: pane screen, repro-related pids, local log tails
[group("debug")]
debug-posh-mux-repro-capture:
    #!/usr/bin/env bash
    set -uo pipefail
    dir="{{ justfile_directory() }}/.tmp/muxrepro"
    echo "== pane (window 0) =="
    tmux capture-pane -p -t posh-muxrepro:0 || echo '(no tmux session)'
    echo
    echo "== repro processes (client, mux daemon) =="
    pgrep -af 'nix-profile/bin/posh|posh-server' || echo '(none)'
    echo
    echo "== client stderr =="
    tail -5 "$dir/client-stderr.log" 2>/dev/null || true
    echo
    echo "== local POSH_DEBUG_LOG tail =="
    tail -8 /tmp/posh-muxrepro.log 2>/dev/null || echo '(no log yet)'
    echo
    echo "== repro mux daemon log =="
    tail -6 "${XDG_RUNTIME_DIR:-/tmp}/posh-muxrepro"/mux/*.log 2>/dev/null || echo '(no mux log yet)'
    exit 0

# snapshot the remote's posh/fish process tree (pid, parent, pgid, state,
# start time) — run before/after a repro step to bracket exactly which process
# died and when, and to spot orphaned shells left by a killed daemon
[group("debug")]
debug-posh-remote-ps host="posh-remote":
    #!/usr/bin/env bash
    set -euo pipefail
    ssh {{ host }} bash -s <<'EOF'
    set -uo pipefail
    ps -eo pid,ppid,pgid,stat,lstart,args | grep -E 'posh|fish' | grep -vE 'grep|bash -s|sshd'
    exit 0
    EOF

# Tear down the mux-repro: the tmux session, the LOCAL repro mux daemon (its
# argv mirrors the client's, so after the tmux kill any surviving match is the
# daemon), and the isolated POSH_DIR. With host given, also kill the repro
# sessions and the repro-spawned agent peer on the remote — required between
# runs that must NOT reuse the previous run's daemons (e.g. verifying a fixed
# binary: a live mux daemon short-circuits the ssh bootstrap, so
# POSH_SERVER_CMD never engages and the old remote stack keeps serving).
[group("debug")]
debug-posh-mux-repro-stop host="":
    #!/usr/bin/env bash
    set -uo pipefail
    tmux kill-session -t posh-muxrepro 2>/dev/null || true
    sleep 1
    pkill -f 'posh [^ ]*:(muxrepro|muxfix)' 2>/dev/null || true
    rm -rf "{{ justfile_directory() }}/.tmp/muxrepro" "${XDG_RUNTIME_DIR:-/tmp}/posh-muxrepro"
    if [ -n "{{ host }}" ]; then
      ssh {{ host }} bash -s <<'EOF'
    for s in muxrepro muxrepro2 muxfix muxfix2; do posh kill "$s" 2>/dev/null; done
    pkill -f 'posh-server new --channels agent --client-id' 2>/dev/null
    exit 0
    EOF
    fi
    echo "stopped"

# Read the LOCAL per-destination mux daemons' state (posh#161 triage): the
# `posh mux ls --raw` status lines, each daemon socket's owning pid, and each
# daemon's always-on log — where the new ref-lifecycle (+ipc-ref/-conn-drop),
# wire-recv-error, and SIGUSR2 status lines land. Read-only. NOTE: on a
# healthy IDLE M1 connection the remote sends nothing unprompted, so a large
# heard= age is NORMAL; the `mux wire recv error` lines (ECONNREFUSED = the
# remote endpoint's port is gone) are the remote-death evidence, not the age.
#
# read local mux daemon status, pids, and log tails
[group("debug")]
debug-posh-mux-log lines="40":
    #!/usr/bin/env bash
    set -uo pipefail
    uid="$(id -u)"
    base="${POSH_DIR:-${XDG_RUNTIME_DIR:-/run/user/$uid}/posh}"
    dir="$base/mux"
    echo "== posh mux ls --raw =="
    posh mux ls --raw || true
    echo
    echo "== daemon sockets -> pids =="
    found=0
    for s in "$dir"/*.sock; do
      [ -e "$s" ] || continue
      found=1
      pid="$(ss -xlp 2>/dev/null | grep -F "$s" | grep -o 'pid=[0-9]*' | head -1 || true)"
      echo "$s ${pid:-pid=?}"
    done
    [ "$found" = 1 ] || echo "(no mux sockets under $dir)"
    echo
    for f in "$dir"/*.log; do
      [ -e "$f" ] || { echo "(no mux logs under $dir)"; break; }
      echo "--- $f"
      tail -n {{ lines }} "$f"
      echo
    done
    exit 0

# Drive the posh#161 sequence DETERMINISTICALLY, no network fault needed:
# SIGSTOP the local mux daemon for <secs> (default 75 — past the remote's 15 s
# agent fast-fail AND its 60 s PEER_TIMEOUT exit), then SIGCONT and print both
# sides' evidence: the local mux log (recv errors after resume = the remote
# port died) and the remote agent dir + its persistent mux-<client-id>.log
# (the fast-fail edge, the agent/sock unlink, and the exit-reason line).
# CAUTION — this stalls agent forwarding and any POSH_MUX_SESSIONS channels
# riding this daemon for the duration (plain per-connection sessions are
# unaffected), and until the reconnect gap is fixed the daemon stays a zombie
# afterward: recovery needs every local invocation for the destination to
# exit (refs=0 + linger) so a fresh spawn re-bootstraps.
#
# reproduce the posh#161 silence sequence against a live mux daemon
[group("debug")]
debug-posh-mux-silence-repro host secs="75" key="":
    #!/usr/bin/env bash
    set -euo pipefail
    uid="$(id -u)"
    base="${POSH_DIR:-${XDG_RUNTIME_DIR:-/run/user/$uid}/posh}"
    dir="$base/mux"
    k='{{ key }}'
    if [ -z "$k" ]; then
      socks=("$dir"/*.sock)
      [ -e "${socks[0]}" ] || { echo "no mux daemon under $dir" >&2; exit 1; }
      [ "${#socks[@]}" = 1 ] || { echo "several mux daemons under $dir; pass key=<name> (one of: ${socks[*]##*/})" >&2; exit 1; }
      sock="${socks[0]}"
    else
      sock="$dir/$k.sock"
      [ -e "$sock" ] || { echo "no such mux socket: $sock" >&2; exit 1; }
    fi
    pid="$(ss -xlp 2>/dev/null | grep -F "$sock" | grep -o 'pid=[0-9]*' | head -1 | cut -d= -f2 || true)"
    [ -n "$pid" ] || { echo "cannot resolve the owning pid of $sock (ss -xlp)" >&2; exit 1; }
    echo "== remote agent dir BEFORE (on {{ host }}) =="
    ssh {{ host }} 'ls -l --time-style=full-iso "/run/user/$(id -u)/posh/agent/" 2>/dev/null || echo "(no agent dir)"'
    echo
    echo ">> SIGSTOP mux daemon pid=$pid ($sock) for {{ secs }}s…"
    kill -STOP "$pid"
    sleep '{{ secs }}'
    kill -CONT "$pid"
    echo ">> resumed; giving the daemon a beat, then dumping its status (SIGUSR2)"
    sleep 2
    kill -USR2 "$pid" 2>/dev/null || echo "(daemon died while stopped?)"
    sleep 1
    echo
    echo "== local mux daemon log tail =="
    tail -n 30 "${sock%.sock}.log" 2>/dev/null || echo "(no log at ${sock%.sock}.log)"
    echo
    echo "== remote agent dir AFTER =="
    ssh {{ host }} 'ls -l --time-style=full-iso "/run/user/$(id -u)/posh/agent/" 2>/dev/null || echo "(no agent dir)"'
    echo
    echo "== remote agent-endpoint log (persists across the endpoint exit) =="
    ssh {{ host }} 'tail -n 30 "/run/user/$(id -u)/posh/agent/"mux-*.log 2>/dev/null || echo "(no agent log — remote posh predates the posh#161 instrumentation?)"'
    exit 0

# Probe whether ~1400-byte datagrams actually traverse the path to a peer
# (posh fragments to ~1400B; tailscale's MTU is 1280, so oversized datagrams
# depend on IP-layer fragmentation the path may not deliver). Sends ICMP at
# a fits-in-MTU size and at posh's datagram size, fragmentation permitted.
#
# probe the path MTU behavior toward a peer address
[group("debug")]
debug-posh-mtu-probe peer:
    #!/usr/bin/env bash
    set -uo pipefail
    for size in 1152 1252 1372 1400; do
      echo "== icmp payload $size (packet ~$((size + 48)) for v6) =="
      ping -c 3 -W 2 -s "$size" "{{ peer }}" 2>&1 | tail -2
    done
    exit 0

# Build .#posh and copy its closure to a remote host, so the remote has the same
# instrumented posh-server the local client will exec via POSH_SERVER_CMD. Run
# after a code change; prints the store path. Non-interactive (no launch).
# `posh-remote` is an ssh alias — map it to your host in ~/.ssh/config, or pass
# host=<your-host>.
#
# build .#posh and copy its closure to a remote host
[group("debug")]
debug-posh-copy-server host="posh-remote":
    #!/usr/bin/env bash
    set -euo pipefail
    out="$(nix build .#posh --no-link --print-out-paths)"
    echo ">> copying $out closure to {{ host }}…" >&2
    nix copy --to "ssh://{{ host }}" "$out"
    echo "$out"

# Run the locally-built (instrumented) posh CLIENT against a remote host with the
# SAME build serving as the server, without touching the remote's PATH: build
# .#posh, copy the closure to the remote, then exec the client with
# POSH_SERVER_CMD pointed at the copied server's binary. Keeps the #83
# instrumented client+server in lockstep. Interactive — run from your terminal.
#
# run the locally-built posh client against a remote serving the same build
[group("debug")]
debug-posh-run host="posh-remote" target="posh-remote" *args:
    #!/usr/bin/env bash
    set -euo pipefail
    out="$(nix build .#posh --no-link --print-out-paths)"
    echo ">> built $out; copying closure to {{ host }}…" >&2
    nix copy --to "ssh://{{ host }}" "$out"
    echo ">> client -> {{ target }}, POSH_SERVER_CMD=$out/bin/posh-server" >&2
    exec env POSH_SERVER_CMD="$out/bin/posh-server" "$out/bin/posh" {{ target }} {{ args }}

# Print the most recent wedge-forensics bundle for a roaming posh CLIENT pid.
# A bundle is written on an apply-stall (ReackAndWait), and on demand via the
# SIGUSR2 dump or the "Dump wedge forensics" palette command. The .txt carries
# the verdict (SHORT_BASE prefix+suffix>applied = the #90 wedge; LEN_OK = #94
# content divergence); the sibling .applied/.diff hold the raw bytes for an
# offline apply_diff re-run. See remote/diag.rs::capture_forensics.
# Usage: just debug-posh-forensics 12345
#
# print the most recent wedge-forensics bundle for a client pid
[group("debug")]
debug-posh-forensics pid:
    #!/usr/bin/env bash
    set -euo pipefail
    pid='{{ pid }}'
    uid="$(id -u)"
    base="${POSH_DIR:-${XDG_RUNTIME_DIR:-/run/user/$uid}/posh}"
    txt="$(ls -t "$base"/posh-forensic-client-"$pid"-*.txt 2>/dev/null | head -n1 || true)"
    if [ -z "${txt:-}" ] || [ ! -f "$txt" ]; then
      echo "no forensic bundle for pid $pid under $base (none captured -- not wedged?)" >&2
      exit 1
    fi
    echo ">> $txt"
    cat "$txt"
    echo "== raw byte siblings (for an offline apply_diff re-run) =="
    ls -l "${txt%.txt}.applied" "${txt%.txt}.diff" 2>/dev/null || true

# Start a detached loopback roaming server (worktree debug binary) running a
# long `sleep`, for HEADLESS transport debugging — e.g. exercising
# debug-posh-dump without a tty. Prints the server's CONNECT line, then the
# server double-forks and detaches; find its pid with debug-posh-procs and tear
# it down with `kill`. Debug-only; the hermetic gate is build-rust.
#
# start a detached loopback roaming server running a long sleep
[group("debug")]
debug-posh-server-smoke secs="600":
    #!/usr/bin/env bash
    set -euo pipefail
    cd '{{ justfile_directory() }}'
    nix develop --command cargo build -q -p posh
    # Foreground returns once the daemon has double-forked away (prints CONNECT +
    # "[posh-server detached]"); the detached server runs `sleep {{ secs }}`.
    # POSH_DEBUG_LOG is cleared so the SIGUSR2 dump exercises its own default
    # per-pid sink (<runtime>/posh/posh-server-<pid>.log), not a pre-armed file.
    env -u POSH_DEBUG_LOG target/debug/posh server new -4 -- sleep '{{ secs }}'

# End-to-end smoke for POSH_DEBUG_LOG (github #70): a loopback roaming server
# and a real `posh client` over UDP, both armed with ONE temp POSH_DEBUG_LOG,
# then asserts the log gained `[stats]: client ...` and `[stats]: server ...`
# lines carrying their keys. Covers the wiring the unit tests cannot: the
# client needs a tty (it runs under `poshterity record`, which gives it a pty
# and drives it with a script), and the per-process LOGGER and env are global,
# so it is a serialized lane of two real processes, not a parallel cargo test.
# The server's command prints a line every 200 ms so frames keep flowing and
# both sides have something to flush (stats lines are emitted only when dirty,
# at most once a second). Prints the matching lines on success; on failure,
# the whole log. The detached server exits with the client's shutdown (both
# write a `final` line), or else on its POSH_SERVER_NETWORK_TMOUT (5 s).
# Debug-only; the hermetic gate is build-rust.
#
# smoke-test POSH_DEBUG_LOG over a loopback server + client
[group("debug")]
debug-posh-debug-log-smoke:
    #!/usr/bin/env bash
    set -euo pipefail
    cd '{{ justfile_directory() }}'
    nix develop --command cargo build -q -p posh -p poshterity
    posh="$PWD/target/debug/posh"; pt="$PWD/target/debug/poshterity"
    dir="$(mktemp -d /tmp/posh-dlog-XXXXXX)"
    trap 'rm -rf "$dir"' EXIT
    log="$dir/debug.log"
    out=$(POSH_DEBUG_LOG="$log" POSH_SERVER_NETWORK_TMOUT=5 \
        "$posh" server new -4 -- sh -c 'while :; do echo tick; sleep 0.2; done')
    read -r port key < <(awk '/POSH CONNECT/ {print $3, $4}' <<<"$out")
    # Wait for the session on the client's screen, then let both stats
    # collectors pass a few flush intervals before the script ends and
    # poshterity hangs the client up.
    printf 'wait-for tick\nsleep 3\n' >"$dir/drive"
    POSH_KEY="$key" POSH_DEBUG_LOG="$log" "$pt" record --out "$dir/client.castx" \
        --size 80x24 --script "$dir/drive" -- "$posh" client -4 127.0.0.1 "$port" >/dev/null
    missing=()
    for key in '[stats]: client srtt=' 'frames rx=' 'bytes_rx=' 'predict active=' \
        'render writes=' 'loop iters=' \
        '[stats]: server srtt=' 'frames tx=' 'diff_saved=' 'bytes_tx=' 'retransmit='; do
      grep -qF -- "$key" "$log" || missing+=("$key")
    done
    if [ "${#missing[@]}" -gt 0 ]; then
      echo "debug-posh-debug-log-smoke: FAIL — missing from $log:" >&2
      printf '  %s\n' "${missing[@]}" >&2
      echo "== log ==" >&2
      cat "$log" >&2
      exit 1
    fi
    grep -F '[stats]:' "$log"
    echo "debug-posh-debug-log-smoke: ok — client and server stats lines present"

# Reproduce the daemon's MAX_CLIENT_BACKLOG (16 MiB) client-drop (github #11):
# spawn an ISOLATED local session (own POSH_DIR) whose command floods stdout,
# connect a STALLED reader (a raw unix-socket client that never drains — see
# below), and watch the daemon's per-client write_buf grow until it drops the
# "slow client". Answers whether output can reach ~17 MB (the field symptom).
# The stalled reader is a BASELINE client (bare Init, no cap table), so the
# daemon queues raw Tag::Output for it — every byte, no diff coalescing (the
# former FRAMES=on|0 switch is gone with the daemon gate, posh#171). FLOOD
# picks the content: distinct = each line unique; static = a repeated line.
# Cleanup on exit. Read-only wrt your real sessions (isolated POSH_DIR).
# Debug-only; hermetic gate is build-rust.
# Usage: just debug-posh-backlog-repro [distinct|static]
#
# reproduce the daemon's MAX_CLIENT_BACKLOG slow-client drop
[group("debug")]
debug-posh-backlog-repro flood="distinct":
    #!/usr/bin/env bash
    set -euo pipefail
    cd '{{ justfile_directory() }}'
    nix develop --command cargo build -q -p posh
    posh="$PWD/target/debug/posh"
    # SHORT POSH_DIR under /tmp: a unix socket path is capped at ~107 bytes, so a
    # deep mktemp -d under the worktree .tmp overflows (MAX_SOCKET_PATH).
    dir="/tmp/posh-backlog-$$"; mkdir -p "$dir"; export POSH_DIR="$dir"
    name=bk
    log="$dir/default/$name.log"
    client_pid=""
    cleanup() {
      [ -n "$client_pid" ] && kill "$client_pid" 2>/dev/null || true
      POSH_DIR="$dir" "$posh" kill "$name" 2>/dev/null || true
      rm -rf "$dir"
    }
    trap cleanup EXIT INT TERM
    # The flood command runs as the session program. Fast floods with NO
    # per-line subshell (a fork-per-line throttles to a trickle). `static` =
    # `yes` repeating one padded line (coalesces under frames). `distinct` = a
    # tight loop printing a counter + a precomputed 80-char pad, so each line
    # differs (defeats diff-coalescing) yet stays fast.
    case '{{ flood }}' in
      static) flood_cmd='pad=$(printf "%080d" 0); yes "$pad"' ;;
      *)      flood_cmd='pad=$(printf "%080d" 0); i=0; while :; do printf "%d %s\n" "$i" "$pad"; i=$((i+1)); done' ;;
    esac
    # The stalled reader below sends a BARE 4-byte Init (no cap table), so the
    # daemon treats it as a baseline client and queues raw Tag::Output — the
    # un-coalesced path — regardless of any env (the POSH_SESSION_FRAMES gate
    # is retired, posh#171).
    echo ">> POSH_DIR=$dir  (baseline client: raw Tag::Output)  flood={{ flood }}" >&2
    # Detached daemon running the flood (no client yet). Inherits the env above.
    "$posh" attach --detach "$name" -- bash -c "$flood_cmd" >/dev/null
    sock="$dir/default/$name"
    # A STALLED reader, WITHOUT posh attach: `posh attach` needs a tty on stdin
    # (RawMode::enable errors "not a terminal") AND a tty stdin EOFs and exits
    # before we can stop it — both fight a headless stall. Instead connect to the
    # daemon's unix socket directly, send a minimal valid Init (Tag::Init=7, a
    # 4-byte resize payload rows=24 cols=80 — the daemon accepts a bare 4-byte
    # Init), then NEVER read. The daemon queues PTY output to this client's
    # write_buf, which grows unbounded until it crosses MAX_CLIENT_BACKLOG and
    # the daemon drops the "slow client" — the exact github #11 path.
    python3 -c '
    import socket, struct, sys, time
    s = socket.socket(socket.AF_UNIX)
    s.connect(sys.argv[1])
    s.sendall(bytes([7]) + struct.pack("<I", 4) + struct.pack("<HH", 24, 80))
    time.sleep(120)  # hold the socket open; never read -> backlog grows
    ' "$sock" >/dev/null 2>&1 &
    client_pid=$!
    echo ">> stalled raw-socket reader pid=$client_pid connected (never reads)" >&2
    echo ">> watching daemon log for a backlog drop (<=30s)…" >&2
    # Poll the daemon log for the drop line; report the observed backlog size.
    for _ in $(seq 1 60); do
      if [ -f "$log" ] && grep -q 'dropping slow client' "$log" 2>/dev/null; then
        echo ">> REPRODUCED — daemon dropped the stalled client:" >&2
        grep 'dropping slow client' "$log" | tail -n1
        echo ">> (16 MiB = 16777216; observed backlog above)" >&2
        exit 0
      fi
      sleep 0.5
    done
    echo ">> NOT reproduced within 30s. Daemon log tail:" >&2
    [ -f "$log" ] && tail -n 5 "$log" >&2 || echo "(no daemon log at $log)" >&2
    echo ">> With frames on + a coalescing flood this is EXPECTED (no overflow)." >&2

# Kill any leaked `bk` flood daemons from debug-posh-backlog-repro and remove its
# isolated /tmp/posh-backlog-* POSH_DIRs. The repro's EXIT trap can be skipped
# when its shell is torn down out from under it (e.g. an MCP recipe-runner
# killing the process group before the trap runs), orphaning the detached flood
# daemon — this reaps those. The [b]k class stops pkill matching this recipe's
# own command line. Safe: matches only the exact repro flood signature.
#
# reap leaked bk flood daemons and their isolated POSH_DIRs
[group("debug")]
debug-posh-backlog-cleanup:
    #!/usr/bin/env bash
    set -uo pipefail
    if pkill -f 'posh attach --detach [b]k -- bash -c'; then
      echo ">> killed leaked bk flood daemon(s)"
    else
      echo ">> no leaked bk flood daemons"
    fi
    shopt -s nullglob
    for d in /tmp/posh-backlog-*; do
      rm -rf "$d" && echo ">> removed $d"
    done
    exit 0

# Render the styled `posh list` table (the sc-list-style TTY default) against
# throwaway sessions in an isolated POSH_DIR, under a fake TTY (util-linux
# `script`) so the pretty path triggers headlessly. Visual dev-loop check for
# the table renderer; both table shapes are unit-tested in session/mesa.rs.
#
# render the styled posh list table under a fake TTY
[group("debug")]
debug-posh-list-table:
    #!/usr/bin/env bash
    set -euo pipefail
    cd '{{ justfile_directory() }}'
    nix develop --command cargo build -q -p posh
    dir=$(mktemp -d)
    # `|| true` keeps set -e from aborting the trap mid-way (a dead session
    # makes `kill` fail), which would leak the temp dir and the other session.
    trap 'POSH_DIR=$dir target/debug/posh kill alpha 2>/dev/null || true; POSH_DIR=$dir target/debug/posh kill beta 2>/dev/null || true; rm -rf "$dir"' EXIT
    export POSH_DIR=$dir
    target/debug/posh attach --detach alpha -- sleep 60 >/dev/null
    target/debug/posh attach --detach beta -- sleep 60 >/dev/null
    script -qec "$PWD/target/debug/posh list" /dev/null

# Show exactly which escape sequences `posh list` writes under a fake TTY for a
# given environment, e.g. `just debug-posh-list-env "NO_COLOR=1"` or
# `just debug-posh-list-env "TERM=dumb"` (posh#124: dumb = plain, no escapes at
# all; NO_COLOR = same layout, no colour). Prints the table through `cat -v` so
# ESC shows as ^[, then counts escape bytes and colour SGRs. Isolated POSH_DIR.
#
# show the escape sequences posh list writes under a fake TTY for an env
[group("debug")]
debug-posh-list-env env="":
    #!/usr/bin/env bash
    set -euo pipefail
    cd '{{ justfile_directory() }}'
    nix develop --command cargo build -q -p posh
    dir=$(mktemp -d)
    trap 'POSH_DIR=$dir target/debug/posh kill alpha 2>/dev/null || true; POSH_DIR=$dir target/debug/posh kill beta 2>/dev/null || true; rm -rf "$dir"' EXIT
    export POSH_DIR=$dir
    target/debug/posh attach --detach alpha -- sleep 60 >/dev/null
    target/debug/posh attach --detach beta -- sleep 60 >/dev/null
    out=$(mktemp)
    # shellcheck disable=SC2086
    env -u NO_COLOR {{ env }} script -qec "$PWD/target/debug/posh list" /dev/null > "$out"
    echo ">> env: {{ env }}"
    cat -v "$out"
    echo ">> escape bytes: $(tr -cd '\033' < "$out" | wc -c)"
    echo ">> colour SGRs (30-37/38/39/40-49/90-97/100-107): $(grep -aoE $'\033\\[(3[0-9]|4[0-9]|9[0-7]|10[0-7])[;m]' "$out" | wc -l)"
    rm -f "$out"

# Run the INSTALLED posh's `list` against the real socket dir under a fake TTY
# (util-linux `script`), so the tty-gated mux + remote-endpoints sections
# (RFC 0013 §4) print headlessly. The agent dev-loop check for "which peers is
# this host serving, on what build" — the isolated-table twin is
# debug-posh-list-table.
#
# Render this host's REAL `posh mux ls` table with the locally built binary
# under a fake tty (so mesa styles it), then the `--raw` lines it was parsed
# from — the dev-loop for the mux table's columns (remote/mux_ls.rs).
#
# render the locally built posh mux ls table (+ --raw) under a fake TTY
[group("debug")]
debug-posh-mux-table:
    #!/usr/bin/env bash
    set -euo pipefail
    cd '{{ justfile_directory() }}'
    nix develop --command cargo build -q -p posh
    script -qec "$PWD/target/debug/posh mux ls" /dev/null
    echo "== --raw =="
    "$PWD/target/debug/posh" mux ls --raw

# print the real host's posh list table headlessly (a fake tty, so it styles)
[group("debug")]
debug-posh-ls:
    script -qec "posh list" /dev/null

# Census the posh builds actually RUNNING on this host, not just the one on
# PATH: the binaries on disk, every session daemon (`posh status <name>` ->
# `daemon=`), every client attached to one (the same response's `build=`, which
# is how a viewport's own build surfaces), every mux daemon (`posh mux ls --raw`
# -> `self=`), and every Architecture-A roaming server (`<base>/remote/*.status.pid`).
# Ends with the DISTINCT builds seen and a verdict line.
#
# Why this exists: a long-lived daemon keeps running the code it was started
# with, so one host routinely runs several builds at once while every one of
# them reports the same POSH_VERSION — which is what makes "reproduces in this
# viewport, not that one" hard to pin. `posh list` marks such a session with
# "old build <sha>" (posh#206); this census also covers clients, mux daemons
# and Architecture-A servers. Read-only; pair with debug-posh-procs.
#
# list every distinct posh build running on this host
[group("debug")]
debug-posh-builds:
    #!/usr/bin/env bash
    # Deliberately no `-e`: every probe below talks to a live daemon over a
    # socket, and one unreachable session must not abort the census.
    set -uo pipefail
    seen="$(mktemp)"
    trap 'rm -f "$seen"' EXIT
    # $1 = where the build was observed, $2 = the build string. Everything is
    # normalised to the one spelling `<ver>+<sha>` here, so the distinct-set at
    # the end counts BUILDS and not renderings of the same build. A daemon
    # still running a pre-composed-build build renders `<ver>(<sha>)` (with or
    # without a space) — fold that legacy spelling in rather than counting it
    # as a build of its own. A parenthesised non-build note ("(unreachable…)")
    # starts with `(`, so it survives unfolded and is skipped below.
    norm() { sed 's/^\([^ (][^ (]*\) *(\([^)]*\))$/\1+\2/'; }
    note() {
      b="$(printf '%s' "$2" | norm)"
      printf '  %-34s %s\n' "$1" "$b"
      case "$b" in *+*) printf '%s\n' "$b" >>"$seen" ;; esac
    }
    # A session daemon and an Architecture-A roaming server answer the SAME
    # status shape (RFC 0014 §4.1), so one probe serves both.
    daemon_build() { sed -n 's/.*daemon=\([^ ]*\).*/\1/p' | head -n1; }

    echo "== binaries on disk =="
    for b in "$(command -v posh 2>/dev/null)" \
      '{{ justfile_directory() }}/result/bin/posh' \
      '{{ justfile_directory() }}/target/debug/posh'; do
      [ -n "$b" ] && [ -x "$b" ] || continue
      # `posh <ver>+<sha>` -> `<ver>+<sha>`; an older binary's
      # `posh <ver> (<sha>)` reaches note() intact and is folded by norm().
      v="$("$b" version 2>/dev/null | sed -n 's/^posh //p')"
      note "${b/#$HOME/\~}" "${v:-(no version output)}"
    done

    echo "== session daemons (and their attached clients) =="
    names="$(posh list --json 2>/dev/null | grep -o '"name":"[^"]*"' | cut -d'"' -f4)"
    [ -n "$names" ] || echo "  (no sessions in this group)"
    for n in $names; do
      st="$(posh status "$n" 2>&1)"
      note "daemon $n" "$(printf '%s\n' "$st" | daemon_build)"
      # Each attached client reports its own Ident as `build=<ver>+<sha>`; a
      # roaming client's entry arrives via the relay, so a viewport on another
      # machine shows up here too.
      printf '%s\n' "$st" | sed -n 's/.*build=\([^ ]*\).*/\1/p' | sort -u \
        | while read -r b; do note "  client of $n" "$b"; done
    done

    echo "== mux daemons =="
    raw="$(posh mux ls --raw 2>/dev/null)"
    if [ -n "$raw" ]; then
      # `self=<ver>+<sha>` is one token; a pre-composed-build daemon renders
      # `self=<ver> (<sha>)`, whose space the first expression folds away (it
      # rewrites the whole line, so the catch-all below cannot double-print).
      printf '%s\n' "$raw" \
        | sed -n -e 's/.*\bself=\([^ ]*\) (\([^)]*\)).*/\1+\2/p' \
                 -e 's/.*\bself=\([^ ]*\).*/\1/p' | sort -u \
        | while read -r b; do note "mux daemon" "$b"; done
    else
      echo "  (no mux daemons)"
    fi

    echo "== roaming servers (Architecture A) =="
    uid="$(id -u)"
    base="${POSH_DIR:-${XDG_RUNTIME_DIR:-/tmp/posh-$uid}/posh}"
    found=
    for f in "$base"/remote/*.status.pid; do
      [ -e "$f" ] || continue
      found=1
      p="$(basename "$f" .status.pid)"
      # A leftover pidfile whose server is gone answers nothing; say so rather
      # than emitting a blank build.
      b="$(posh status "remote-$p" 2>&1 | daemon_build)"
      note "remote-$p" "${b:-(unreachable — stale pidfile?)}"
    done
    [ -n "$found" ] || echo "  (none under $base/remote)"

    echo "== distinct builds seen =="
    sort -u "$seen" | sed 's/^/  /'
    count="$(sort -u "$seen" | grep -c .)"
    if [ "$count" -le 1 ]; then
      echo "verdict: one build in play"
    else
      echo "verdict: $count DISTINCT builds in play — a fix deployed to one of"
      echo "         them does not reach the others until their processes restart"
    fi

# Spin up ONE fresh roaming server for hand-testing the command palette, with NO
# ambient paths. Kills any lingering posh servers, builds the hermetic toolset
# (absolute /nix/store paths; posh + posh-palette co-installed so Ctrl-^ finds the
# renderer next to itself), starts the server running $SHELL (fish) detached, and
# prints the exact client command to paste — eliminating the stale-binary and
# port-race confusion of leaning on target/debug or ./result. Tear down later
# with: pkill -f '[p]osh server new'. Debug-only; the hermetic gate is build-rust.
#
# start one fresh roaming server for hand-testing the command palette
[group("debug")]
debug-posh-palette-demo:
    #!/usr/bin/env bash
    set -euo pipefail
    cd '{{ justfile_directory() }}'
    # The [p] character class stops pkill from matching its own command line
    # (the classic self-kill footgun).
    pkill -f '[p]osh server new' || true
    sleep 0.5
    posh="$(nix build .#default --no-link --print-out-paths)/bin/posh"
    fish="$(command -v fish || echo /bin/sh)"
    out=$(SHELL="$fish" env -u POSH_DEBUG_LOG POSH_SERVER_NETWORK_TMOUT=3600 \
        setsid "$posh" server new -4)
    echo "$out"
    read -r port key < <(awk '/POSH CONNECT/ {print $3, $4}' <<<"$out")
    echo
    echo "=== paste this to connect (absolute store path, no env juggling): ==="
    echo "POSH_KEY=$key $posh client -4 127.0.0.1 $port"

# Scan a posh server/client debug log for STALLS: consecutive records whose
# leading [epoch-ms] timestamps jump by more than THRESH ms (default 5000). The
# periodic [stats] flush fires every 1-3s while the loop is alive, so one large
# gap == the event loop was parked (a roaming wedge / no-paint freeze) for that
# long. Pass a pid (resolves the default per-pid sink under <runtime>/posh) or an
# explicit log path. Prints each gap with its two boundary records (last srtt /
# outstanding / retransmit before the freeze are right there). Read-only.
# Usage: just debug-posh-log-gaps 12345 [thresh_ms]   or   ... /path/to.log [thresh_ms]
#
# scan a posh debug log for event-loop stalls
[group("debug")]
debug-posh-log-gaps target thresh="5000":
    #!/usr/bin/env bash
    set -euo pipefail
    t='{{ target }}'
    if [ -f "$t" ]; then
      f="$t"
    else
      uid="$(id -u)"
      base="${POSH_DIR:-${XDG_RUNTIME_DIR:-/run/user/$uid}/posh}"
      f="$base/posh-server-$t.log"
      [ -f "$f" ] || f="$base/posh-client-$t.log"
    fi
    [ -f "$f" ] || { echo "no log for '$t' (tried it as a path, then posh-{server,client}-$t.log under $base)" >&2; exit 1; }
    echo ">> $f"
    awk -v thresh='{{ thresh }}' '
      substr($0,1,1) == "[" {
        rb = index($0, "]")
        if (rb < 3) next
        ts = substr($0, 2, rb-2) + 0
        if (have && ts - prev > thresh) {
          dt = ts - prev
          ngaps++
          printf "GAP %d ms (%.1fs, ~%.1f min) ending at line %d:\n", dt, dt/1000, dt/60000, NR
          printf "  before: %s\n", prevline
          printf "  after:  %s\n", $0
        }
        prev = ts; prevline = $0; have = 1
      }
      END {
        if (have) printf "(scanned %d records, last ts %d; %d gap(s) over %d ms)\n", NR, prev, ngaps+0, thresh
      }
    ' "$f"

# Pinpoint a posh transport BLACKOUT in a server log when the event loop never
# stalled (debug-posh-log-gaps finds nothing) but the user still saw a no-paint
# freeze: the client became unreachable, so the server kept tx-ing frames that
# were never acked. That shows up as a burst in the cumulative `retransmit`
# counter + `outstanding` (unacked frames) climbing while srtt/rto inflate, then
# a collapse on recovery. Reports every record whose retransmit grew by >RT
# (default 40) since the prior record, or whose outstanding is >=OUT (default 8),
# and the single worst retransmit jump. Read-only.
# Usage: just debug-posh-log-loss 12345 [retransmit_delta] [outstanding_min]
#
# pinpoint a transport blackout in a posh server log
[group("debug")]
debug-posh-log-loss target rt="40" out="8":
    #!/usr/bin/env bash
    set -euo pipefail
    t='{{ target }}'
    if [ -f "$t" ]; then
      f="$t"
    else
      uid="$(id -u)"
      base="${POSH_DIR:-${XDG_RUNTIME_DIR:-/run/user/$uid}/posh}"
      f="$base/posh-server-$t.log"
      [ -f "$f" ] || f="$base/posh-client-$t.log"
    fi
    [ -f "$f" ] || { echo "no log for '$t' (tried it as a path, then posh-{server,client}-$t.log under $base)" >&2; exit 1; }
    echo ">> $f"
    awk -v rt='{{ rt }}' -v outmin='{{ out }}' '
      substr($0,1,1) == "[" {
        rb = index($0, "]"); ts = substr($0, 2, rb-2) + 0
        r=""; o=""; s="";
        for (i=1;i<=NF;i++) {
          if ($i ~ /^retransmit=/) r = substr($i,12)+0
          else if ($i ~ /^outstanding=/) o = substr($i,13)+0
          else if ($i ~ /^srtt=/) s = $i
        }
        if (r == "") next
        dr = (haveR ? r - prevR : 0)
        flag = ""
        if (haveR && dr > rt) flag = flag sprintf(" retransmit+%d", dr)
        if (o != "" && o+0 >= outmin) flag = flag sprintf(" outstanding=%d", o)
        if (flag != "") printf "L%d ts=%d %s%s  (retransmit=%d)\n", NR, ts, s, flag, r
        if (haveR && dr > maxdr) { maxdr=dr; maxln=NR; maxts=ts }
        prevR=r; haveR=1
      }
      END { printf "(max retransmit jump = +%d at line %d, ts %d)\n", maxdr+0, maxln+0, maxts+0 }
    ' "$f"

# Read the forwarded-agent health out of a posh CLIENT log: the two things the
# agent telemetry answers that nothing else does.
#
#   1. SPURIOUS CHANNELS (posh#147). `opened` is cumulative — every agent channel
#      ever accepted. On an idle connection it MUST NOT move. Growth with no
#      `git push`/`ssh` in that window means something is opening channels that
#      nobody asked for, which reports to the user as agent use and eats the
#      notice's rate limit. This is exactly the bug that ran for months in
#      shipped telemetry because nothing printed it.
#   2. RETRANSMISSION COST (posh#142). `resent` is agent bytes put on the wire
#      that the peer had already been sent: the unacked tail rides EVERY message
#      until acked, so cumulative-only acknowledgement's real cost is this
#      number, not an argument from first principles. A resent share near 0%
#      says selective acks would buy nothing on this path; a large one is the
#      evidence for adding them.
#
# Needs records carrying the server's agent block, i.e. client dumps (SIGUSR2 /
# `just debug-posh-dump`, or the palette's agent info) taken while forwarding was
# active. Read-only.
# Usage: just debug-posh-agent 12345 [idle_open_warn]
#
# report forwarded-agent health from a posh client log
[group("debug")]
debug-posh-agent target warn="1":
    #!/usr/bin/env bash
    set -euo pipefail
    t='{{ target }}'
    if [ -f "$t" ]; then
      f="$t"
    else
      uid="$(id -u)"
      base="${POSH_DIR:-${XDG_RUNTIME_DIR:-/run/user/$uid}/posh}"
      f="$base/posh-client-$t.log"
      [ -f "$f" ] || f="$base/posh-server-$t.log"
    fi
    [ -f "$f" ] || { echo "no log for '$t' (tried it as a path, then posh-{client,server}-$t.log under $base)" >&2; exit 1; }
    echo ">> $f"
    awk -v warn='{{ warn }}' '
      substr($0,1,1) == "[" && /agent=\(/ {
        rb = index($0, "]"); ts = substr($0, 2, rb-2) + 0
        ch=""; op=""; sent=""; queued=""; res=""
        for (i=1;i<=NF;i++) {
          g = $i; gsub(/[()]/, "", g)
          if (g ~ /^agent=chans=/) ch = substr(g,13)+0
          else if (g ~ /^opened=/)  op = substr(g,8)+0
          else if (g ~ /^sent=/)    sent = substr(g,6)+0
          else if (g ~ /^queued=/)  queued = substr(g,8)+0
          else if (g ~ /^resent=/)  res = substr(g,8)+0
        }
        if (op == "") next
        n++
        if (!have) { firstTs=ts; firstOp=op; have=1 }
        # prevSet, not have: the first record has nothing to diff against, and
        # comparing against an unset prevOp reports the whole count as a jump.
        if (prevSet && op - prevOp >= warn && prevCh == 0 && ch == 0) {
          printf "L%d ts=%d opened +%d with NO live channel either side -- spurious?\n", \
                 NR, ts, op - prevOp
        }
        prevOp=op; prevCh=ch; prevSet=1
        lastTs=ts; lastOp=op; lastSent=sent; lastQ=queued; lastRes=res
      }
      END {
        if (!have) { print "(no agent records -- forwarding off, or the log predates the agent block)"; exit }
        span = lastTs - firstTs
        printf "records=%d span=%dms channels_opened=%d (+%d over the log)\n", \
               n, span, lastOp+0, lastOp-firstOp
        if (span > 0) printf "  open rate = %.2f/min\n", (lastOp-firstOp) * 60000.0 / span
        printf "agent bytes: sent=%d queued=%d resent=%d", lastSent+0, lastQ+0, lastRes+0
        if (lastSent+0 > 0) printf "  (%.1f%% resent)", 100.0 * lastRes / lastSent
        printf "\n"
        if (lastRes+0 == 0) print "  => cumulative-only ack has cost this connection NOTHING (posh#142)"
      }
    ' "$f"

# Explain a high posh retransmit rate by probing the underlying network path: is
# the Tailscale link to a roaming peer DIRECT or DERP-relayed, and what's its real
# latency/loss? `tailscale ping` reports `via DERP(region)` vs `via <ip>:<port>`
# (direct) — a relayed path adds a WAN hop and is the usual cause of 100ms+ srtt
# and steady UDP loss. Also prints the peer's `tailscale status` line (endpoint /
# relay) and the host's UDP error counters + the posh socket's own drop count, so
# socket-level receive drops (RcvbufErrors) are distinguished from path loss.
# Read-only. PEER is the roaming client's 100.x address (from debug-posh-dump's
# `remote=`); PORT defaults to the server's 60001. Usage: just debug-posh-net 100.x.y.z
#
# probe the Tailscale path to a roaming peer (direct vs DERP)
[group("debug")]
debug-posh-net peer port="60001":
    #!/usr/bin/env bash
    set -euo pipefail
    peer='{{ peer }}'
    echo "== tailscale status (peer line) =="
    tailscale status | grep -F "$peer" || echo "(peer $peer not listed in tailscale status)"
    echo
    echo "== tailscale ping $peer (stops at first DIRECT, else shows DERP) =="
    timeout 20 tailscale ping "$peer" || true
    echo
    echo "== posh UDP socket (drops/backlog, port {{ port }}) =="
    ss -uapmi "sport = :{{ port }}" || true
    echo
    echo "== host UDP error counters =="
    nstat -a -s -z 2>/dev/null | grep -i udp || true

# Time the two lookups the mux endpoint key now makes before an open
# (posh#293): `ssh -G <name>` and the resolver's canonical-name lookup
# (getent ahosts, the same getaddrinfo path). Prints milliseconds per run for
# each name, so the added open time is a number on the issue, not a guess.
# Try a name that resolves (localhost), one that never does (x.invalid), and,
# off the network, any name. The key falls back to the typed name if a lookup
# passes 1000 ms. Read-only. Usage: just debug-endpoint-name-time localhost x.invalid
#
# time the lookups behind the canonical mux endpoint key
[group("debug")]
debug-endpoint-name-time +names:
    #!/usr/bin/env bash
    set -uo pipefail
    ms() { echo $(( ( ${EPOCHREALTIME/./} - $1 ) / 1000 )); }
    for name in {{ names }}; do
      for run in 1 2 3; do
        t=${EPOCHREALTIME/./}; ssh -G -- "$name" >/dev/null 2>&1; g=$(ms "$t")
        t=${EPOCHREALTIME/./}; getent ahosts "$name" >/dev/null 2>&1; r=$(ms "$t")
        echo "$name run $run: ssh -G ${g} ms, resolver ${r} ms"
      done
    done

# Quantify the real loss+latency on the direct Tailscale path to a roaming peer
# (the wireguard tunnel that carries posh's UDP) with ICMP, and report THIS host's
# NAT/firewall posture via `tailscale netcheck`: UDP reachability, hard-NAT
# (MappingVariesByDestIP), and whether any port-mapping protocol (UPnP/NAT-PMP/PCP)
# is available. Hard NAT + no port-mapping == fragile, loss-prone direct paths —
# the usual root cause of a high posh retransmit rate even when the link reports
# "direct". Read-only. Usage: just debug-posh-pathloss 100.x.y.z [count]
#
# measure path loss/latency to a roaming peer and this host's NAT posture
[group("debug")]
debug-posh-pathloss peer count="20":
    #!/usr/bin/env bash
    set -euo pipefail
    peer='{{ peer }}'
    echo "== ping (loss/rtt on the tailscale path, {{ count }} probes) =="
    ping -c '{{ count }}' -i 0.25 -w 25 "$peer" || true
    echo
    echo "== tailscale netcheck (NAT / firewall / port-mapping posture) =="
    timeout 25 tailscale netcheck || true

# posh#100 background-bleed: the BCE-on-scroll test. posh-term fills scrolled-in
# lines with the active pen's background (scroll_up_n -> blank_style, terminal.rs),
# but kitty does NOT background-color-erase that scroll — so the SAME bytes render
# clean in pure kitty but leave a stuck steel-blue line after a round-trip through
# posh (posh-term models the BCE, new_frame paints it into the client). Two cases,
# NO forced resize (natural width, so no wrap confound):
#   E1  scroll a DECSTBM region with the bg pen STILL ACTIVE  -> BCE fills the new
#       bottom line with steel-blue in posh-term's model
#   E2  identical, but reset the pen (ESC[0m) BEFORE the scroll -> default pen, no
#       spurious bg (the control)
# Prediction: pure kitty shows BOTH clean; through posh, E1's scrolled-in line
# (row 9) is steel-blue and E2's (row 19) is not. That difference IS #100.
# Cat .tmp/bleedscroll.raw once in a raw kitty and once inside posh; report each.
#
# write the posh#100 BCE-on-scroll synthetic to .tmp/bleedscroll.raw
[group("debug")]
debug-posh-bleed-scroll:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p .tmp
    out=.tmp/bleedscroll.raw
    E=$'\033'
    BG="${E}[0;48;2;38;79;120m"
    R="${E}[0m"
    {
      printf '%s[2J' "$E"
      printf '%s[2;1H%sE1: DECSTBM region rows 5-9, scroll with the bg pen ACTIVE (BCE).' "$E" "$R"
      printf '%s[3;1H%s    After the scroll, row 9 should be BLANK. Steel-blue there = #100.' "$E" "$R"
      printf '%s[5;9r' "$E"                                              # region rows 5-9
      printf '%s[9;1H%s  E1 bottom-margin fill (scrolls up)  \r\n%s%s[r' "$E" "$BG" "$R" "$E"
      printf '%s[12;1H%sE2 (control): same, but ESC[0m BEFORE the scroll (default pen).' "$E" "$R"
      printf '%s[13;1H%s    Row 19 should be BLANK in every terminal.' "$E" "$R"
      printf '%s[15;19r' "$E"                                            # region rows 15-19
      printf '%s[19;1H%s  E2 bottom-margin fill (scrolls up)  %s\r\n%s[r' "$E" "$BG" "$R" "$E"
      printf '%s[22;1H%sE1=row9 (expect bleed via posh only)   E2=row19 (expect always clean)' "$E" "$R"
      printf '%s[24;1H' "$E"
    } > "$out"
    echo "wrote $out ($(wc -c < "$out") bytes) at the terminal's natural size (no resize)"
    echo "test A (pure kitty): cat $out ; sleep 20 ; reset   -> expect BOTH rows 9 and 19 clean"
    echo "test B (inside posh): cat $out ; sleep 20 ; reset   -> expect row 9 steel-blue, row 19 clean"

# posh#100 background-bleed: report a terminal's `bce` (background-color-erase)
# terminfo capability — the crux of the bug. kitty deliberately omits bce; the
# xterm lineage has it. mosh's renderer gates its erase optimization on the
# CLIENT's bce (Display::can_use_erase = has_bce || default-pen); posh-term's
# model BCEs unconditionally. Read-only. Usage: just debug-term-bce xterm-kitty
#
# report a terminal's bce terminfo capability
[group("debug")]
debug-term-bce term:
    #!/usr/bin/env bash
    set -euo pipefail
    if ! command -v infocmp >/dev/null 2>&1; then
      echo "infocmp not on PATH" >&2; exit 1
    fi
    if ! infocmp -1 '{{ term }}' >/dev/null 2>&1; then
      echo "{{ term }}: not in the terminfo DB"; exit 0
    fi
    if infocmp -1 '{{ term }}' | grep -qE '^\s*bce,'; then
      echo "{{ term }}: bce = YES (BCE — scroll/erase keep the pen background)"
    else
      echo "{{ term }}: bce = no (non-BCE — scroll/erase fall back to default background)"
    fi

# posh#100: render the BCE-on-scroll synthetic through the server->client round
# trip (poshterity render) into the exact CLIENT tty bytes a roaming posh client
# would paint — so #100 reproduces in a PURE kitty with NO live posh session, and
# (post-fix) this same file must render clean. Writes .tmp/bleedscroll-client.raw.
# SIZE is the client width (default 80x24). Rebuild-free: uses debug cargo.
#
# render the BCE-on-scroll synthetic into the client tty bytes
[group("debug")]
debug-posh-bleed-render size="80x24":
    #!/usr/bin/env bash
    set -euo pipefail
    raw="$PWD/.tmp/bleedscroll.raw"
    [ -f "$raw" ] || { echo "missing $raw — run: just debug-posh-bleed-scroll" >&2; exit 1; }
    out="$PWD/.tmp/bleedscroll-client.raw"
    nix develop --command cargo run -q -p poshterity -- \
      render --raw "$raw" --size '{{ size }}' > "$out"
    echo "wrote $out ($(wc -c < "$out") bytes) — the CLIENT tty bytes for bleedscroll.raw"
    echo
    echo "cat it into a PURE kitty (NO posh):  cat $out ; sleep 20 ; reset"
    echo "row 9 (E1): steel-blue = the #100 bleed (pre-fix); CLEAN = fixed (ADR 0005)."
    echo "row 8 stays steel-blue either way — the fill text that scrolled up (legit)."

# Render PlantUML doc(s) to PNG and display them inline. Serves the
# architecture-diagram review dev-loop (e.g. the FDR 0012 topology sketches
# under .tmp/). A multi-diagram .puml yields several PNGs (name, name_001,
# ...); all are shown in order. Display prefers the kitty graphics protocol
# (icat) and DEGRADES to a chafa unicode preview when that fails — icat
# needs a kitty-family terminal reached directly (the graphics escapes and
# the pixel-size query do not survive a posh session or tmux; posh-term
# does not model the kitty image protocol). plantuml gets an explicit
# nixpkgs fonts.conf: a bare `nix run` java app has no FONTCONFIG_FILE on
# NixOS and warns "Cannot load default config file".
#
# render .puml file(s) to PNG and show them inline (kitty icat, chafa fallback)
[group("debug")]
debug-render-puml +files:
    #!/usr/bin/env bash
    set -euo pipefail
    cd '{{ justfile_directory() }}'
    FONTCONFIG_FILE="$(nix build --no-link --print-out-paths 'nixpkgs#fontconfig.out')/etc/fonts/fonts.conf"
    export FONTCONFIG_FILE
    show() {
      if command -v kitten >/dev/null 2>&1 && kitten icat "$1" 2>/dev/null; then return; fi
      if command -v kitty >/dev/null 2>&1 && kitty +kitten icat "$1" 2>/dev/null; then return; fi
      echo "(kitty graphics unavailable in this terminal path — chafa preview; open $1 for full quality)"
      # -f symbols: chafa auto-detects kitty from $TERM and would emit the
      # SAME swallowed graphics escapes; character art survives everywhere.
      nix run nixpkgs#chafa -- -f symbols "$1"
    }
    for f in {{ files }}; do
      [ -f "$f" ] || { echo "missing $f" >&2; exit 1; }
      nix run nixpkgs#plantuml -- -tpng "$f"
      for png in "${f%.puml}"*.png; do
        echo "── $png"
        show "$png"
      done
    done
