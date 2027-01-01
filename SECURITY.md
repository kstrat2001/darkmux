# Security Policy

darkmux is a personal project, semver-stable as of v1.0.0, released under the
MIT license with no warranty (see [DISCLAIMER.md](./DISCLAIMER.md)). This file describes how to
report a vulnerability and what the project's threat model is — what darkmux
does and does not defend against — so you can make an informed decision about
where and how to run it.

## Reporting a vulnerability

**Please report security issues privately, before public disclosure.**

- Open a [private security advisory](https://github.com/kstrat2001/darkmux/security/advisories/new)
  on the repository (GitHub → Security → Report a vulnerability). This is the
  preferred channel.
- If you cannot use GitHub advisories, file a normal issue that says *only*
  "security issue, please enable private reporting" — without details — and the
  maintainer will open a private channel.

Please do not open a public issue or PR that describes an exploit before a fix
is available. This is a solo-maintained project; fixes ship on the maintainer's
schedule, but security reports are triaged first.

This request applies to issues someone else finds. It does not bind the
maintainer's own self-disclosure: when a published claim about darkmux turns
out to be wrong, the maintainer may correct the record immediately, because
correcting a claim he made outranks an embargo he would only be keeping from
himself (see [darkmux#1769](https://github.com/kstrat2001/darkmux/issues/1769)
for the case that established this).

## Supported versions

As of v1.0.0, darkmux follows semver. The current `5.x` line receives security
fixes and maintenance, shipped as a new `5.x` release. Older major versions
(`0.x` through `3.x`; there was no `4.x` release, the line went from 3.13.0 to
5.0.0) get no backports; upgrade to the `5.x` line to receive fixes. Pin a
version for reproducibility, but track the `5.x` line for security updates.

| Version | Supported |
| ------- | --------- |
| `5.x` (current) + `main` | ✅ |
| `3.x` and older | ❌ (upgrade to `5.x`) |

## Threat model

darkmux is a **single-operator, local-first tool**. The trust boundary is *your
machine and the people who can reach it*. It is not a multi-tenant service and
makes no attempt to defend one user from another on a shared host. Within that
frame:

### What darkmux defends

- **The observability viewer escapes all record-derived content.** Flow records
  can carry attacker-influenced strings (a tool in a dispatch's sandbox can write
  its own trajectory events; see *Known limitations* below). The viewer
  (`darkmux serve`) HTML-escapes every record field it renders and routes all
  click handling through a single delegated listener with no inline event
  handlers, so a crafted identifier in a flow record cannot execute script in
  your browser. This is enforced by build-time guards in the serve crate.
- **Secrets stay out of plaintext config.** A Redis password is never written to
  `config.json` — it lives in the macOS Keychain, is read at runtime, and is
  never logged. Every Redis URL is wrapped so its `Debug`/`Display` redacts the
  password; the raw value is only exposed at the point of connection. On
  non-macOS, the full URL is supplied via `DARKMUX_REDIS_URL` (your
  responsibility to keep out of shell history / logs).
- **Daemon binds to loopback by default.** `darkmux serve` binds `127.0.0.1`
  unless you explicitly bind elsewhere. CORS is deny-by-default — no origin,
  `null` included, is allowed until you name it; every origin (dev-server
  origins, or `null` for a genuine `file://` viewer) is opt-in via
  `DARKMUX_DAEMON_CORS_ORIGINS` ([#2155](https://github.com/kstrat2001/darkmux/issues/2155)
  — `null` was previously allowed unconditionally, which let a sandboxed
  iframe on any site read the daemon's read routes; it no longer is).
- **No shell interpolation of untrusted strings.** Dispatch invokes Docker and
  subprocesses through argument vectors (`Command::arg`), not a shell string, so
  record/identifier values cannot inject shell commands. Seatbelt and Landlock
  sandboxes are run by fixed `/bin/sh -c` scripts that take each value as a
  positional argument, and the few host paths that must sit inside a shell
  command are quoted first (`darkmux_sandbox::sh_quote`). Operator-supplied
  identifiers (e.g. `mission_id`) are validated against an identifier charset at
  the CLI boundary.
- **Path parameters are validated.** The daemon's date-scoped flow endpoints
  accept only a strict `YYYY-MM-DD` shape, so a request cannot traverse the
  filesystem.

### What darkmux does NOT defend (by design)

- **AI-generated code is not sandboxed for security.** The internal runtime
  runs each dispatch in the sandbox `runtime.sandbox` names, with
  kernel-enforced *workspace* isolation.
  - On a Mac by default, macOS Seatbelt (`sandbox-exec`). The run reads the
    system's own programs and libraries (Homebrew's included) and its mounts
    (darkmux's own verified Node.js among them), never the rest of your home,
    and writes only its writable mounts and its own directory, but it runs as
    you, on the host. Its process limit is the kernel's
    `RLIMIT_NPROC`, which macOS counts per user: it stops a fork bomb, but the
    room is shared with every other process of yours. Its memory limit
    (`sandbox.memory`, default `4g`) is a once-a-second watch on its resident
    memory that stops its largest processes once it is over, and the run
    itself when that does not help, not a ceiling the kernel holds; a process
    that starts a session of its own (`setsid`) is neither counted nor stopped.
  - On a Linux whose kernel supports it (Landlock ABI 6, Linux 6.12, and
    unprivileged user namespaces), Landlock: user, mount and pid namespaces
    (and a network namespace when the run has no network) with Landlock on
    top. The run sees only the system's programs and libraries, `/etc` without
    its secrets, its mounts and its own directory, but it runs as you, on the
    host, with no memory or process limit.
  - Under `docker` (the default where neither runs, and the opt-in
    anywhere), a per-invocation Docker container, which holds both limits in
    its cgroup and on macOS is a VM boundary.

  Under Seatbelt and Landlock, a dispatch's TCP listeners are read every
  second and one beyond the loopback stops it: detection with a window, not
  a boundary. Each sandbox is better than a bare directory, and none is a
  guarantee against a determined adversary. Run only on a machine where that
  risk is acceptable. (See [DISCLAIMER.md](./DISCLAIMER.md).)
- **The daemon's reads are unauthenticated by default.** With `serve.read_auth`
  off (the default), anyone who can reach the daemon, directly or through
  `tailscale serve`, can read your flow records and load the viewer, whether or
  not a fleet token is set. Turning it on requires the serve token for any read
  not from this machine (a request proxied to loopback included). Fleet work
  submission always requires the token plus a network-verified sender. Keep the
  daemon on loopback, or behind a private network (Tailscale); do not expose
  `darkmux serve` to the public internet.
- **Flow records are not authenticated.** Any process that can write to the
  flows directory or the Redis stream can author records. The audit sink (below)
  makes *post-hoc tampering detectable*, but nothing makes the live stream
  unforgeable.
- **The audit sink is a detection substrate, not a prevention one.** The opt-in
  `DARKMUX_AUDIT_DIR` sink writes records into a BLAKE3 hash chain, and
  `darkmux flow integrity-check` walks that chain. It does not make records
  impossible to alter, and running it does not by itself make you compliant
  with any regulatory framework. darkmux makes no compliance claim: producing
  evidence and being compliant are different things, and only the second one
  needs a lawyer.
- **Known gaps in the audit chain, stated plainly.** The
  [#1769](https://github.com/kstrat2001/darkmux/issues/1769) bypass — where a
  record carrying an unrecognized enum value skipped content verification
  entirely, so its other fields could be rewritten while the chain still
  validated — is **closed** as of 2026-08-11
  ([#1772](https://github.com/kstrat2001/darkmux/pull/1772)): the chain now
  hashes the stored bytes rather than a re-serialization of a parsed struct,
  so there is no parse step left to skip.

  What remains is structural rather than a bug.

  **Truncating the tail of a file is undetectable, and it is the least
  conspicuous of the ceilings below** — it leaves a present, plausible-looking file
  rather than a missing day. Delete the last record line (or the last k of them)
  and the walk sees a shorter but fully consistent chain: every `prev_hash`
  links, every byte-hash matches, the file reports valid. Nothing records how many records a file should contain or
  hashes its tail. The next append then extends the chain from the truncated
  end, so the deletion is permanent. Note this is *not* addressed by anchoring
  the chain root: a root anchor proves where the chain started, not where it
  should have ended. A tail anchor or an external high-water mark would be
  needed.

  A write interrupted mid-line is handled by the next append, which moves the
  incomplete bytes to a `<day>.jsonl.torn-<ts>` sidecar beside the day file and
  continues the chain from the last complete line; `flow integrity-check` and
  `darkmux doctor` name the sidecar. Anyone with write access can produce the
  same file shape, so a sidecar is a signal to look, not a finding. Where
  nothing was written to that day file since, the incomplete line is still in
  it: `flow integrity-check` names it as a torn last line, not a break, and
  verifies the lines before it. That covers only a line with no newline after it
  that starts as darkmux writes one and links to the record before it, as far as
  its `prev_hash` is still readable; a payload with no `prev_hash` before it is
  a break. A last record that is complete but
  edited, a half line with anything after it, and text darkmux never writes are
  breaks. **An edit to the last record is undetectable once its end is cut off
  too**, if only by one byte: the hash covers the whole record, so what is left
  of it cannot be checked. Cut before its `prev_hash`, it also hides records
  removed just before it, as a plain cut of the end does. A torn last line is
  therefore a signal to look, not proof of a crash.

  A day file whose chain **starts over** is flagged, not passed: one cut to a
  header-shaped prefix (its bytes go to a `<day>.jsonl.torn-restart-<ts>`
  sidecar), one cut to whitespace, and one emptied to 0 bytes (an empty restart
  sidecar; the file is flagged before the next write too). An emptied file is
  told apart from one just created by its timestamps (modified after it was
  born), so on a filesystem that records no creation time, or after someone
  resets the modification time, an emptied file reads as new. `flow
  integrity-check` exits **3** for a restart: every chain verifies, but it does
  not cover the whole day. It exits 3 as well when the local flow files record
  a **dropped audit write** (`audit.write_failed`, left when the audit sink
  could not write a record) on any day the audit trail covers, since the chain
  itself cannot show a record that never reached it; `darkmux doctor` names
  those days. A break (exit 2) wins over both. It exits **1** when the audit
  folder cannot be read, or when auditing is on and the folder holds no audit
  files.

  **Whole-file deletion is undetectable**, because each per-day file seeds its
  own chain and nothing records which files should exist.

  And the chain root is **un-anchored** — computed and stored locally — so an
  attacker with write access who rewrites a file wholesale (fresh header,
  recomputed hashes, relinked `prev_hash`) produces one that validates.

  **A restart can be hidden.** Empty a day file (or cut it to a header-shaped
  prefix), let the next write reseed it, then delete the restart sidecar that
  write left: the day file holds a short chain that verifies, nothing else
  records that it started over, and `flow integrity-check` exits 0. The
  sidecar is the only record of the restart, and anyone with write access to
  the audit dir can remove it.

  **A dropped audit write can be hidden.** Its only record is the
  `audit.write_failed` breadcrumb in the local flow file, and the local flow
  files are not hash-chained: delete those lines and neither `darkmux doctor`
  nor `flow integrity-check` reports the gap.

  All five ceilings are inherent to an anchorless local chain. What the walk
  does catch: in-place edits, reordering, insertion, and **any deletion that is
  not a pure suffix** — removing the first record, or a run from the middle,
  breaks the following record's `prev_hash` linkage. Only records removed from
  the very end leave nothing behind to disagree with.

  A file that cannot be content-verified at all — a file from before 2.6.0,
  or one whose `hash_format` header marker has been removed or names another
  format — is reported as a break at line 1 (exit 2, a `darkmux doctor`
  failure), never as verified
  ([#1775](https://github.com/kstrat2001/darkmux/issues/1775)). Archive such
  a file so a fresh chain can start. A day file that cannot be read is reported
  the same way (exit 2), and the other files are still checked.

  Treat all of this as a supporting detective control composed with disk
  encryption and filesystem permissions, not as a standalone guarantee against
  a local attacker.
- **Model behavior is not policed.** darkmux faithfully executes what the model
  produces. Review agent output before it touches anything you care about.

## Known limitations (tracked)

These are accepted, documented gaps — not undisclosed vulnerabilities:

- **Trajectory event injection ([#237](https://github.com/kstrat2001/darkmux/issues/237)).**
  Tools in a dispatch's sandbox (its container, under Docker) can write to the
  dispatch trajectory file, which the host
  tailer turns into flow records. The identifier fields on those records
  (`session_id`, `machine_id`, `handle`, `model`, `mission_id`) are **stamped by
  the host** from the dispatch context, not read from the sandbox, so a
  sandbox influences only the record *payload* (tool name, finish reason,
  reasoning text, detector detail). That payload is (a) output-encoded at the
  viewer, so it can't execute script, and (b) **size-bounded at ingest** so a
  sandbox can't inject a pathologically large field into the flow stream /
  audit chain / Redis (`reasoning_text` ≤ 256 KiB; `tool_name` / `finish_reason`
  / detector `detail` ≤ 4 KiB). The residual is that a sandbox can still emit
  *plausible* (well-formed, in-bounds) telemetry about its own run: a
  self-affecting concern bounded by the operator's per-dispatch caps, not a
  cross-trust-boundary one.
- **CORS origin normalization ([#289](https://github.com/kstrat2001/darkmux/issues/289)).**
  The `DARKMUX_DAEMON_CORS_ORIGINS` allowlist matches origins by normalized
  string (lowercased scheme/host, trailing slash stripped) but does not collapse
  port-equivalent or hostname-alias forms (`http://localhost` vs
  `http://localhost:80`; `localhost` vs `127.0.0.1`). Configure origins
  consistently. The secure default (loopback bind, deny-by-default CORS) is
  unaffected.

## Scope

In scope: the darkmux binary, the `darkmux serve` daemon and viewer, the
internal runtime, and the dispatch path. Out of scope: vulnerabilities in
third-party software darkmux orchestrates or depends on (LMStudio, Docker,
the models you load) — report those to their respective projects.
