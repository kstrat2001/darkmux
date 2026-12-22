---
name: darkmux-bootstrap
description: First-time darkmux setup walkthrough. Detects the operator's hardware tier, helps author + confirm the profile registry, and validates end state with `darkmux doctor`. Read + propose pattern — operator runs the commands; the skill confirms each step took effect. Run this once on a fresh machine, or any time `darkmux doctor` surfaces structural drift.
user_invocable: true
allowed-tools: "Bash(darkmux:*),Bash(lms:*),Read"
---

# Darkmux bootstrap

This skill walks an operator through getting a fresh darkmux installation to a clean state on their machine. It works alongside the operator's frontier session: the skill reads state, names what's missing, and asks the operator before they run any mutating command. **Operator-sovereignty:** every change runs at the operator's hand, not the skill's.

The skill assumes darkmux is installed (`darkmux --version` works). If not, point the operator at "Install" in the README.

## Step 0 — Confirm darkmux and its engine are alive

```bash
darkmux --version
lms --version              # only if LM Studio is this machine's engine
darkmux doctor | head -40
```

If any of the three errors:

- `darkmux --version`: stop the skill. Re-run after `brew tap kstrat2001/tap && brew install darkmux` (or `cargo install --path .` from a source checkout).
- `lms --version`: LM Studio's CLI isn't on PATH. This matters only when LM Studio is the machine's engine: tell the operator to install it (https://lmstudio.ai/) and verify `lms ls` works. Tensorfold, Flint, a server the operator runs, or a hosted endpoint also work; `darkmux init` lists the engines it finds.
- `darkmux doctor` errors before producing any output: the binary built but env is misconfigured. Ask the operator to share the error and pause the skill.

**Report to operator**: which of the three are alive, which are missing. Don't continue past this step unless `darkmux doctor` returns at least a partial report.

## Step 1 — Detect hardware tier

```bash
darkmux doctor -v 2>&1 | grep -E "platform|machine_id"
```

`-v` prints every check; without it, passing checks collapse to a count.

Look for:
- `platform` line names the operator's hardware tier (`m-series-128`, `m-series-64`, `m-series-32`, `generic`)
- `machine_id` line names the operator's machine identifier

If doctor errors on the platform check, stop and surface the error. Otherwise report the tier, then help the operator get a profile in place for it. Model selection is theirs; they pick from what LMStudio offers. Two ways forward:

- **Scan + suggest**: run `/darkmux-scan-and-suggest` (sibling skill), which walks through the `lms ls` catalog and proposes profile shapes for each downloaded model.
- **Draft a profile manually**: pick a model from `lms ls`, then run `darkmux profile draft <name> -m <model_key> -t mid` to generate a starter profile JSON. Copy the output into `~/.darkmux/profiles.json` and tune.

Continue with the operator's tier.

## Step 2 — Check what models are downloaded

See what's on disk so the operator can pick from real options when authoring a profile:

```bash
lms ls | head -50
```

If the models the operator wants aren't present, they download them via the LMStudio UI (or `lms get <model>`). Re-run `lms ls` to confirm they appear.

## Step 3 — Profile registry

Check whether `~/.darkmux/profiles.json` has profiles:

```bash
darkmux profile list 2>&1 | head -20
```

Outcomes:

**A. Profiles already exist.** Confirm with the operator that a profile suited to their tier is present, then move on.

**B. No profiles file.** The operator hasn't run `darkmux init` yet. Propose:
> Your profile registry is empty. The default `darkmux init` would create a starter `~/.darkmux/profiles.json` and fill it with a model you have downloaded. Want to run it?
>
> ```bash
> darkmux init
> ```

Ask the operator to run it in their own terminal. When a `config.json` already exists and lacks default settings, `init` names them and asks there before adding any; run without a terminal (as an agent's shell is), it leaves the file alone and says how many are missing. The skills refresh either way.

**C. Profiles file exists but doesn't cover the model the operator wants.** Propose `darkmux profile draft <profile-name> -m <model-id>` (pick a model id from `lms ls`) and ask the operator to add it to `~/.darkmux/profiles.json`.

## Step 4 — Validate the dispatch path

Once profiles + models are in place, confirm a dispatch can load them and run. A dispatch loads whatever models its profile declares, under the resident RAM budget:

```bash
darkmux lab run quick-q
```

This runs a single-turn smoke prompt through the internal runtime, loading the active profile's models on the way. It runs in the sandbox `runtime.sandbox` names: on a Mac, macOS's own Seatbelt by default; on a Linux whose kernel can confine a process (Landlock ABI 6, Linux 6.12, and unprivileged user namespaces), Landlock by default. Neither needs Docker installed or started. Where neither runs, Docker is the default. Before running it, read the `sandbox` row of `darkmux doctor -v`: it names the sandbox in effect and whether it can run here. Docker is the opt-in on a Mac or such a Linux (`darkmux config set runtime.sandbox docker`); propose it only if the operator asks for container isolation, and then doctor's `docker runtime` row says what Docker still needs.

Four outcomes:

**A. The run completes.** The dispatch path is wired up. Move on.

**B. It errors on a missing model.** Back to Step 2: download the model first.

**C. It errors on RAM headroom.** Trim the profile's context length so the loadout fits the resident budget, then re-run.

**D. It errors on the sandbox.** The error names `runtime.sandbox` and the fix; `darkmux doctor`'s `sandbox` row says the same thing. Then re-run.

- Under `seatbelt` (a Mac's default) or `landlock` (such a Linux's default), the runtime is darkmux itself (`darkmux runtime`), so there is nothing to install. The usual cause is a darkmux replaced while a process was running (an upgrade or `brew cleanup`): restart that process, often the `darkmux serve` daemon (`brew services restart darkmux`). To run in Docker instead, propose `darkmux config set runtime.sandbox docker`.
- Under `landlock`, the kernel may lack what it needs (doctor's `sandbox` row names what is missing); propose `darkmux config set runtime.sandbox docker`.
- Under `docker`, Docker is not installed or not running: start it, or on a Mac propose `darkmux config set runtime.sandbox seatbelt` (on a Linux that supports it, `landlock`), which needs no Docker.

## Step 5 — Optional: enable the audit and coordination substrates

Two opt-in integrations, both off by default in `~/.darkmux/config.json`:

- `audit.enabled`: AuditFileSink, a hash-chained detection log
- `redis.enabled`: RedisSink, the shared flow stream for a fleet of machines

These are out of scope for first-time bootstrap. **Sibling skills:**

- `/darkmux-enable-audit`: walks through the audit posture.
- `/darkmux-add-machine`: joins a machine to a fleet, including its Redis settings.

After bootstrap, point the operator at whichever they want.

## Step 6 — Final validation

```bash
darkmux doctor
```

Walk through the output with the operator. Each `⚠` or `✗` line should now have a clear next-step. If everything is `✓` or `ⓘ`, the bootstrap is complete — confirm with the operator and let them get to work.

**Don't auto-mutate state on `⚠` lines.** Surface the hint, propose the command, let the operator decide. This is the same posture as every other step.

## Closing

Report the final state to the operator in one sentence:
> Bootstrap complete — your machine is on tier `<tier>`, profile `<active>`, with `<N>` doctor checks green and `<M>` warnings remaining. Run `darkmux doctor` any time to re-verify, or `/darkmux-status` for a quick look at what's loaded.
