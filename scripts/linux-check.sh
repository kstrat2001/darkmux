#!/usr/bin/env bash
# Linux check, run on a real Linux machine (the Omarchy laptop) before a
# release. CI runs on macOS only, so a `cfg(target_os = "linux")` leaf, the
# darkmux-platform Linux strategy or a dead-code warning only Linux sees is
# compiled nowhere else. Run from the repo root at the commit being released.
set -euo pipefail

if [ "$(uname -s)" != "Linux" ]; then
  echo "linux-check: run this on Linux (this is $(uname -s))" >&2
  exit 2
fi

step() { printf '\n== %s\n' "$1"; }

step "clippy: whole workspace, all targets, no warnings"
# (#3112) darkmux-runtime-linked's library is runtime/src, whose tests need
# runtime/'s own dev-dependencies; they are linted from runtime/.
cargo clippy --workspace --exclude darkmux-runtime-linked --all-targets -- -D warnings

step "tests: the crates whose answers differ by OS"
if command -v cargo-nextest >/dev/null; then
  cargo nextest run -p darkmux-platform -p darkmux-hardware -p darkmux-types
else
  cargo test -p darkmux-platform -p darkmux-hardware -p darkmux-types
fi

step "tests: the listeners' connection caps, judged on Linux's /proc (#3660)"
if command -v cargo-nextest >/dev/null; then
  cargo nextest run -p darkmux-serve -E 'test(/^bounded_serve::/)'
else
  cargo test -p darkmux-serve -- bounded_serve::
fi

step "tests: the Landlock backend's own, on Linux's /proc (#3852, #3853)"
# Its lifecycle scripts read a launcher's start from /proc, so some cases
# (a stop that lands before the start is recorded) only decide here.
if command -v cargo-nextest >/dev/null; then
  cargo nextest run -p darkmux-sandbox -E 'test(/^landlock::/)'
else
  cargo test -p darkmux-sandbox --lib landlock::
fi

step "tests: the Landlock conformance suite, real sandboxes (#3112)"
# Opt-in elsewhere (they start sandboxes, and need Landlock ABI 6 and
# unprivileged user namespaces); this host has both. The shared cases and
# Landlock's own (`landlock_only`) both match the filter.
# `a_pinned_read_write_root_keeps_its_own_times_and_mode` is left out until
# #3876 decides what it promises on Linux (GNU mv falls back to copying).
if command -v cargo-nextest >/dev/null; then
  cargo nextest run -p darkmux-crew --lib --run-ignored only \
    -E 'test(/^sandbox_conformance_tests::landlock/) - test(/a_pinned_read_write_root_keeps_its_own_times_and_mode$/)'
else
  cargo test -p darkmux-crew --lib sandbox_conformance_tests::landlock -- --ignored \
    --skip a_pinned_read_write_root_keeps_its_own_times_and_mode
fi

step "release build"
cargo build --release --bin darkmux
./target/release/darkmux --version

# CI (the self-hosted Omarchy job) skips doctor: it reads the runner user's
# ~/.darkmux, not a configured install.
if [ "${LINUX_CHECK_SKIP_DOCTOR:-}" != "1" ]; then
  step "doctor (read-only; review the Linux rows by eye)"
  ./target/release/darkmux doctor || echo "doctor exited $? (read the rows above)"
fi

printf '\nlinux-check: PASS (clippy, OS tests, listener caps, Landlock tests and conformance, release build). Doctor output is for review.\n'
