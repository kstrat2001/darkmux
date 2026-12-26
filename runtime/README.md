# darkmux-runtime

In-house container-bounded agent runtime for darkmux. Replaced the legacy openclaw shell-out path for `darkmux dispatch` with a lean Alpine container that darkmux owns end-to-end. It runs in the sandbox `runtime.sandbox` names: that container under `docker`, or on the host itself, as the `darkmux runtime` subcommand, under Seatbelt (a Mac's default) or Landlock (the default on a Linux that supports it).

**The only dispatch path for `darkmux dispatch`** (it was the default across the 1.x line; the openclaw shell-out alternative was removed on the 2.0 track — see [#1405](https://github.com/kstrat2001/darkmux/issues/1405)).

## Why this exists

darkmux historically delegated agent execution to [openclaw](https://github.com/openclaw/openclaw). openclaw is a Discord-first agent framework — darkmux used about 20% of its surface and inherited the rest (workspace bootstrap, multi-channel routing, persona management) as overhead. That worked while darkmux was a profile multiplexer wrapping an existing runtime; it stopped fitting once the crew abstraction landed.

The concrete failure mode that triggered the in-house runtime: a persistent `--workdir` symlink inside an openclaw workspace dir survived across unrelated dispatches and produced a publish-to-public-OSS leak. The deeper architectural smell is *darkmux state lives inside another tool's directory tree.*

A container-bounded in-house runtime replaces both layers:

- darkmux owns the runtime end-to-end (no more 20%-of-openclaw)
- The sandbox is the kernel-enforced boundary (no more soft workspace isolation that depends on code discipline)

## What's in the runtime

| Component | Role |
|---|---|
| `src/lib.rs` | The runtime's one entry, `main_with`: `--check` / `--version` / `run` subcommands |
| `src/main.rs` | The `darkmux-runtime` binary (the Docker image's entrypoint); darkmux runs the same entry as its hidden `darkmux runtime` subcommand (#3112) |
| `src/loop_runner.rs` | Tool-call loop: send → parse → dispatch tools → loop until `stop` |
| `src/lmstudio.rs` | OpenAI-compatible chat-completions HTTP client (hand-rolled `ureq`; no openai SDK) |
| `src/tools/` | Tool implementations: `search`, `read`, `edit`, `write`, `bash` (+ `echo` for unit tests only) |
| `src/tools/workspace.rs` | Path validators — canonicalize + `starts_with` check against the workspace root; symlink escapes rejected |
| `src/compaction.rs` | Token-count-aware middle-replace compaction via a companion 4B model |
| `src/trajectory.rs` | Per-dispatch JSONL trajectory, written under `/darkmux-out/.darkmux-runtime/` as events happen; every event is a `darkmux-trajectory` type (`crates/darkmux-trajectory`), the definition the host reads back |

## Tool catalog

| Tool | Signature | Notes |
|---|---|---|
| `search` | `{ pattern, path, max_results? }` | Literal substring match; recurses on dirs; auto-skips dependency/build/hidden dirs; reads at most a file's first 1 MB (what `read` can show) and names the files it cut |
| `read` | `{ path, offset, limit }` | Requires explicit offset+limit; `limit=0` reads full file from offset; never reads past its 1 MB cap |
| `edit` | `{ path, edits: [{old_string, new_string, replace_all?}] }` | Batched, atomic — any edit failing aborts the whole call without modifying the file; refuses, unread, a file over 16 MB |
| `write` | `{ path, content }` | Canonical |
| `bash` | `{ command, timeout_seconds? }` | Runs with cwd=/workspace |

Under a sandbox on the host (Seatbelt, Landlock) the workspace is wherever the host has it, which `DARKMUX_RUNTIME_WORKSPACE` names. Model-facing text then never names that path (#3654). The tool descriptions and the user's message call the workspace the current directory (`/workspace/x` reads `./x`). Every tool runs there, and each path a tool returns is relative to it (`tools::workspace::shown`). A container's text is byte for byte unchanged, and both are pinned in `testdata/request-bytes/`.

Every file tool opens with `O_NOFOLLOW | O_NONBLOCK` and refuses anything but a regular file (a directory, a named pipe, a socket, a device) before it reads or writes a byte: a named pipe would otherwise block a call that has no deadline.

Tool order in the request: `[Search, Read, Edit, Write, Bash]` — search first (positional preference).

The shape converged through an empirical-evaluation arc against the canonical Article 2 long-agentic refresh-token QA workload. Lab notebook Beats 27-29 carry the full reasoning.

## Build + run

From the repo root (the build context is the root: the runtime depends on
`crates/darkmux-trajectory`, and `Dockerfile.dockerignore` here limits the
context to the two crates):

```
# build the image, stamped with the darkmux version it is for; dispatch
# skips (or, when named with --image, refuses) an image whose
# org.opencontainers.image.version label does not match the host (#2923)
docker build --build-arg DARKMUX_VERSION=<version> -f runtime/Dockerfile -t darkmux-runtime .

# default CMD runs the container environment check
docker run --rm darkmux-runtime

# explicit version
docker run --rm darkmux-runtime --version

# mount a host directory as the workspace
docker run --rm -v "$(pwd):/workspace" darkmux-runtime

# real dispatch (model + system prompt + user prompt)
docker run --rm -v "$(pwd):/workspace" darkmux-runtime run \
  --model "darkmux:qwen3.6-35b-a3b-turboquant-mlx" \
  --system "$(cat /path/to/coder.md)" \
  --prompt "your task here"
```

For routine use, the wrapper is `darkmux dispatch <role-id> "<message>"` (default runtime: handles role loading, workspace allocation, model probe, and the sandbox's pre-flight).

## Dispatching into your own environment (`--image`, #703)

`--image` applies only under `runtime.sandbox docker`: Seatbelt and Landlock run this machine's own programs and refuse it. Under `docker`, a dispatch runs in the darkmux runtime image by default (slim: python + node, no compiled-language toolchain). To let the agent **compile/test in-sandbox** (the inner verify loop), point it at an image that has your project's toolchain:

```
darkmux dispatch coder --workdir <repo> --image rust:slim "..."
```

darkmux does **not** ship a catalog of per-language images. Instead it **injects** its agent into the image you name: the static `darkmux-runtime` binary (musl, runs in any Linux image) is extracted once to `~/.darkmux/runtime/` and bind-mounted into your image with the entrypoint overridden. So `--image` accepts *anything* — `rust:slim`, `node:20-bookworm`, **your project's own CI image**, or whatever your `Dockerfile` builds. The model of it: darkmux brings the agent; you bring the environment (the CI-runner / devcontainer pattern).

**Image requirement:** `bash` and coreutils. Debian and Ubuntu images have both; add them to a bare-alpine / busybox image (`rust:alpine`, `*:alpine`). Without `bash` the agent's `bash` tool falls back to `sh`, so such an image still runs, but busybox's `timeout` makes a command that ran out of time come back as `exit: -1` instead of a timeout. (Shell-less distroless images aren't supported.) The cached binary at `~/.darkmux/runtime/darkmux-runtime` is version-stamped AND keyed on the source image's own id (`docker image inspect`, #2386 C4) — a `cargo install` of a new darkmux build and a rebuild of the default image (same tag, new content) both re-extract it automatically on the next `dispatch --image`. A manual `rm ~/.darkmux/runtime/darkmux-runtime` is no longer needed for either case; `darkmux doctor`'s "runtime binary cache" check names the mismatch when one exists.

**Build cache:** `~/.darkmux/cache` is bind-mounted into every dispatch at `/darkmux-cache`, with `CARGO_HOME` / `npm_config_cache` / `PIP_CACHE_DIR` redirected into it — so the inner verify loop reuses downloaded deps across dispatches. The registry/download caches are concurrency-safe; each dispatch's `target/` stays in its own workspace, so concurrent dispatches don't contend on build artifacts.

On a `--profile <profile>@<machine>` dispatch, `--image` is sent to the other machine with the job, and that machine runs it only if its allow-list entry for the sender lists the image (its `--images` scope); otherwise it answers with the refusal. Without an image the job runs on the receiver's own runtime image.

## Environment variables

The runtime reads the env vars below directly. Everything else (model, context
window, compaction tuning, turn/token bounds) arrives as explicit **CLI flags**
from the host dispatcher. The first four are the operator's settings, and they
arrive **host-forwarded**: the host resolves each config-tier setting and always
writes it into the sandbox's environment (#1548's pattern): an explicit
`-e VAR=<value>` on the `docker run`, or the environment a Seatbelt or
Landlock sandbox starts with, never on its argv (#3848). A host-side `export` alone
never reaches the runtime.

| Variable | Default | Effect |
|---|---|---|
| `DARKMUX_INACTIVITY_TIMEOUT_SECONDS` | 600 | Per-dispatch inactivity budget. The runtime-side detector soft-warns at 75%; the host watchdog hard-kills the sandbox at 100%. Both reset on any proof-of-work signal. |
| `DARKMUX_FEEDBACK_INJECTION` | on | Toggles the struggle-detector feedback-injection channel (cycle / tool-failure / reasoning-loop nudges). Set to `0`/`off`/`false`/`no` to disable. |
| `DARKMUX_TURN_DELAY_MS` | 0 | (#2094) Global inter-turn rest — the runtime sleeps this many milliseconds **between turns only** (never before the first turn, never after the last). Recorded as `rest_ms`/`rests`, summed alongside an **unchanged** `wall_ms` (wall stays wall). Clamped against `DARKMUX_INACTIVITY_TIMEOUT_SECONDS`: a value at or above half the inactivity timeout is clamped to half the timeout, with a loud warning naming the clamp — a rest can never itself approach the watchdog's deadline. Never applied on an agentic-remote dispatch (no local GPU on this host to rest). |
| `DARKMUX_RUNTIME_DETECTION_DEGENERACY_POLICY` | `conclude` | Host-forwarded on every dispatch, like the three above it: how much authority the repeated-output detector has (`docs/ENVIRONMENT.md` has the values). |
| `DARKMUX_INACTIVITY_TIMEOUT_SECONDS_SOURCE` | unset | Set by the host beside `DARKMUX_INACTIVITY_TIMEOUT_SECONDS`: which tier supplied the budget, so the runtime's records name it. |
| `DARKMUX_MAX_PAUSE_MS` | 900000 | Set by the host from `runtime.thermal.max_pause_ms`: how old a `pace.json` pause heartbeat may be while still honored. |
| `DARKMUX_RESUME_CHECKPOINT` | unset | The `checkpoint.json` to resume from; the `--resume` flag wins, so it matters only for a manual run. |
| `DARKMUX_RUNTIME_WORKSPACE` | `/workspace` | Set by the host on every Seatbelt and Landlock dispatch: the workspace's host path, which such a sandbox sees in place of `/workspace` (see above). |
| `DARKMUX_RUNTIME_OUT_DIR` | `/darkmux-out` | Set by the host on every Seatbelt and Landlock dispatch: the out-dir's host path, where the trajectory, `checkpoint.json` and `pace.json` go in place of `/darkmux-out` (`src/trajectory.rs`). The runtime's integration tests set it too. |

**Compaction config is NOT read from the environment** (since #368/#482). The host
derives it from `profile.runtime.compaction.*` and passes it as CLI flags —
`--compact-threshold-tokens`, `--compactor-model`, `--compact-threshold-ratio`,
`--context-window`, `--compact-strategy` (the runtime requires at least one of
`--context-window` / `--compact-threshold-tokens`; there is no env fallback). Turn
and cumulative-token bounds arrive the same way via `--max-turns` / `--max-tokens`.
The operator's tuning surface is the profile JSON, not shell env.

**`--compactor-model` is now load-bearing, not cosmetic (#2571).** Omitting it
does not fall back to a runtime default — it disables compaction outright for
that dispatch. The runtime prints a startup disclosure when a real compaction
trigger is configured but no compactor was — either a context window (the
formula/window-derived trigger) or an absolute `--compact-threshold-tokens`
with no window at all; the host prints the equivalent warning before it would
have applied the compaction flags. A dispatch with no compactor still runs
(it just won't compact), so a long-running one will grow its transcript
toward whichever trigger is configured with only the built-in trim between it
and overflow.

## Tests

```
cargo test --release
```

60 unit tests cover tool execution, path validation, compaction logic, and trajectory recording.

## What's NOT in the runtime today

- Multi-agent parallelism inside one container (single agent loop per invocation today; nothing precludes extending to multiple `--agent` flags + parallel loops sharing the workspace)
- Audit-chain wiring at the volume-mount boundary

## Known gaps

The internal runtime is the only dispatch path for `darkmux dispatch`, but a few rough edges remain:

- Migration of crew role definitions (`templates/builtin/roles/*.md`) — several roles still reference the legacy openclaw tool palette (`exec`, `update_plan`, `process`) which don't exist here; the internal runtime ignores them gracefully but the manifests would be cleaner without
- `darkmux init` integration: today's pre-flight is at dispatch time (the sandbox can run here; under Docker, Docker reachable + image present); a separate setup pass during `darkmux init` would catch the prerequisite earlier
