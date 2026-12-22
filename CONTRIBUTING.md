# Contributing to darkmux

darkmux is a Rust CLI. The single binary is `darkmux`, built with `cargo`.

## Quick start

```bash
git clone https://github.com/kstrat2001/darkmux
cd darkmux
cargo build --release
cargo test
```

The release binary lands at `target/release/darkmux`. To install it on `$PATH`:

```bash
cargo install --path .
```

This produces a self-contained binary: built-in workloads (`templates/builtin/workloads/`) are embedded at compile time, so the binary works from any directory without the source tree.

**Enable the repo's git hooks** (one-time, per clone):

```bash
git config core.hooksPath .githooks
```

This wires up `.githooks/pre-commit`, which regenerates `docs/demo/index.html`
whenever you commit a change to `crates/darkmux-serve/assets/next.html` (the
committed React-port build artifact — see `ui/README.md`). darkmux.com/demo
**is** that viewer in playback mode (see `scripts/build-demo.sh`), and CI
fails on drift; the hook keeps you from having to remember.
`git commit --no-verify` bypasses it.

## Development loop

```bash
cargo build              # debug build (faster compile)
cargo t-review           # test ONE area (see the alias table below)
cargo nextest run <name> # run a specific test by name
cargo clippy             # lint
```

**Test the area you touched, not the whole workspace.** Committed cargo aliases
name the areas — `t-flow`, `t-review`, `t-serve`, `t-doctor`, `t-fleet`,
`t-gestalt`, `t-cli`, `t-fast` — and each runs in seconds (`t-flow` is 252
tests in 1.3s; `t-review` is 1324 in 5.3s). `cargo t-all` is the full
workspace, which **CI already runs on every PR** — reach for it locally only
when a change crosses crate boundaries in a way no single area covers, or when
tagging a release. See `.cargo/config.toml` for what each alias covers, and
CLAUDE.md's "Testing — run the area, not the world" for the reasoning.

If you modify the embedded workload manifests under `templates/builtin/workloads/`, you must rebuild; `include_str!` resolves at compile time.

The same holds for the bundled skills under `skills/`. To install a checkout's skills without rebuilding, name the folder: `DARKMUX_SKILLS_DIR=$PWD/skills darkmux init`. `init` never takes skills from the working directory, and installs only `darkmux-*` names from any source.

**Testing:** `cargo nextest run -p <crate>` is the iteration loop (the
`darkmux-serve` suite is ~5s); `cargo nextest run --workspace` is the pre-push
gate (2600+ tests in ~75s, against ~10 minutes for `cargo test --workspace`).
`.config/nextest.toml` sets a per-test `terminate-after`, so a test that HANGS
fails loudly instead of wedging the run. Install with
`cargo install cargo-nextest --locked`.

**Keep working while tests run.** Two cargo invocations share `target/`, so a
background run fights a foreground build for it. `scripts/test-lane.sh` gives a
run its own `CARGO_TARGET_DIR`:

```bash
scripts/test-lane.sh review t-review
```

Kick the lane off first, then keep working. A lane is a full target directory
(~13 GB warm) — keep two or three, not one per area; `rm -rf target/lanes/<name>`
any time.

**Working on the viewer?** The viewer is the React port under `ui/src/` — see
`ui/README.md` for its own dev loop (`bun run dev`, `bun run test`). The
committed build artifact `crates/darkmux-serve/assets/next.html` is an
`include_str!`'d asset the Rust suite never renders, so after `cd ui && bun run
build`, verify by reloading the page rather than by running `cargo test`.
`cargo build -p darkmux-serve` + restart the daemon is the Rust-side loop;
`cargo install --path .` is a full release build and far slower than you need.

## Code style

- Rust 2021 edition, MSRV 1.89 for the `darkmux` binary and for the member crates that use SQLite (`darkmux-crew`, and through it `darkmux-doctor`, `-fleet`, `-lab` and `-serve`), raised by `rusqlite` 0.41 for RUSTSEC-2026-0459 (the binary went 1.80 -> 1.88 for `agent-client-protocol` 2.0.0 before that; see the root `Cargo.toml`'s `rust-version` comment), and 1.86 for the other member crates and `runtime/`. CI's `msrv` job checks each package on the version it declares (`scripts/ci-msrv-check.sh`), so a `rust-version` edit changes the check with it
- No `cargo fmt`: the tree is not rustfmt-clean, so it rewrites unrelated files. Match the surrounding style
- `cargo clippy` clean (warnings tolerated in legacy dead-code paths; new warnings in changed files must be fixed)
- Single-purpose PRs
- Conventional commit messages (`feat:`, `fix:`, `docs:`, `refactor:`, `test:`, `chore:`)
- New external dependencies are scrutinized: darkmux deliberately keeps the dep surface small (see `Cargo.toml`). If a 10-line inline module avoids a crate, prefer that.

## Wire contracts

From 5.0 on, the daemon's HTTP routes and the `--json` shapes are semver contracts, pinned by `tests/cli-json.golden`, `crates/darkmux-serve/route-table.golden` (every route plus its response type's fields) and `ui/src/types/generated/*.ts`. A PR may add to those files; `scripts/contract-additive-guard.py` fails one that removes or changes a line, naming the file and line, unless the PR has the `breaking-v6` label (run `scripts/contract-additive-guard.py --self-test` after editing the guard). The gate switches on at the first `v5.*` tag, so it is a no-op until 5.0 ships.

## Tests

- New features should include tests
- Bug fixes should include a regression test
- Tests that mutate process-level state (`current_dir`, environment variables) must use `#[serial_test::serial]` to avoid races with parallel test runs
- Integration tests live in `tests/cli.rs`. They spawn the compiled binary via `assert_cmd` and assert on its observable surface (stdout/stderr/exit code/run-dir contents)

Tests that depend on a real `lms` binary or a real LMStudio runtime should set `DARKMUX_LMS_BIN=/usr/bin/true` (or similar) so the test runs without those dependencies.

### Viewer e2e (headless browser)

The observability viewer (the React port under `ui/src/`, built to `crates/darkmux-serve/assets/next.html`) has a headless Playwright suite under `tests/e2e/` that drives the *real* viewer over a flow file of attacker-controlled records (`tests/fixtures/xss-flow.jsonl`) and asserts every render path stays inert (output-encoding / XSS gate). It replaces the old manual "open `/play/<date>` and check `window.__xss`" walkthrough.

```bash
cd tests/e2e
npm ci
npx playwright install chromium   # first run only
npx playwright test
```

The config builds the harness the same way `scripts/build-demo.sh` builds the public demo (viewer + injected playback metas), so the test exercises the shipped render path, not a fork. CI runs it automatically when the viewer, demo, fixture, or harness changes. If you touch how records render, add an assertion here.

## Issue reports

When filing a bug, please include:

- darkmux version (`darkmux --version`)
- LMStudio version (`lms --version`) if relevant
- Output of `darkmux machine status`
- A minimal `profiles.json` that reproduces the issue (the `profiles.example.json` in the repo is a starting point)
- Whether `DARKMUX_HOME` is set (it is the one relocation of `~/.darkmux`; a `./.darkmux/` in the working directory is ignored)

## Project structure

darkmux is a Cargo **workspace**: most code lives in focused crates under `crates/` (`darkmux-types`, `darkmux-profiles`, `darkmux-crew`, `darkmux-flow`, `darkmux-lab`, `darkmux-serve`, `darkmux-eureka`, `darkmux-doctor`, `darkmux-fleet`, …), with the agent runtime as its own excluded crate at `runtime/`. The thin binary entrypoint and the CLI verb modules (`flow_cli.rs`, `mission_status.rs`, `role_cli.rs`, `phase_review.rs`, …) live in `src/`. Embedded assets (workload / role / skill manifests + prompts) live under `templates/builtin/`; integration tests are several `*.rs` files under `tests/` that spawn the compiled binary via `assert_cmd`.

The **authoritative, kept-current** map of where each module lives is the **"Where things live"** section of [`CLAUDE.md`](CLAUDE.md); refer to it rather than a parallel list here. A duplicated map is exactly what drifts: this section previously described a pre-workspace `src/` monolith that no longer exists.

For the **conceptual model** the code implements (role families, the mission/phase lifecycle, the internal runtime + compaction, telemetry, and the flow record, each with a `path:line` citation and a shipped-vs-planned line), see [`docs/architecture/CONCEPTS.md`](docs/architecture/CONCEPTS.md). It's the source of truth a new contributor (or agent) should read before changing any of those surfaces.

## Releases

darkmux follows semver as of v1.0.0 (see README.md). The manual release flow:

```bash
# bump the version in every workspace Cargo.toml + refresh the lockfile
cargo build --release
cargo test
git tag vX.Y.Z
git push origin vX.Y.Z
gh release create vX.Y.Z          # the release event publishes the GHCR runtime image
```

Publishing the GitHub release (not just the tag push) is what triggers the GHCR runtime-image publish workflow. A formula `url`/`sha256` bump, once merged, syncs the Homebrew tap. The maintainer automates this whole ceremony with a `/darkmux-point-release` skill kept outside this repo, which also handles the per-crate version bump, the lockfile, and the formula update.
