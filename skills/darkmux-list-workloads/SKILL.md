---
name: darkmux-list-workloads
description: List the workloads available to 'darkmux lab run' — both bundled built-ins and any user-defined manifests. Use this to discover workload IDs before invoking 'darkmux-lab-run'.
user_invocable: true
allowed-tools: "Bash(darkmux:*)"
---

# List workloads

ARGUMENTS: none — this skill takes no arguments.

## Step 1 — List

```bash
darkmux lab workload list
```

## Step 2 — Output shape

A simple newline-separated list of workload IDs:

```
crawl-error-discard
demo-quickstart
medium-coding
quick-coding
quick-q
tool-bench
```

## Step 3 — Suggest follow-ups

Surface the list to the user, then offer the natural next steps:

- "Pass any workload ID to `darkmux-lab-run` to dispatch it"
- "Each ID maps to a JSON manifest under `templates/builtin/workloads/` (built-in), `~/.darkmux/workloads/` (user-defined), or the `workloads/` folder of a registered fixture's eval"

## Notes

- The list is never empty — a fixed set of workloads (`quick-q`, `crawl-error-discard`, `quick-coding`, `medium-coding`, `tool-bench`, `demo-quickstart`) is compiled into the binary itself, so it's always available even on a bare `cargo install`/brew install with no source checkout. (Advanced: `DARKMUX_TEMPLATES_DIR` overrides where on-disk built-in templates are read from, ahead of the embedded set.)
- A registered fixture can bring its own workloads in its eval folder (`pepper-grinder` does). They appear in the list once the fixture is registered, and win over every other source of the same name.
- User-defined workloads under `~/.darkmux/workloads/<id>.json` (or `~/.darkmux/workloads/<id>/workload.json`) shadow built-ins of the same name. This is the darkmux root (`$DARKMUX_HOME` when set), not the shell's cwd: a `./.darkmux/workloads/` is never consulted.
- Workload manifests follow the schema documented in the darkmux repo's `templates/builtin/workloads/` examples.
