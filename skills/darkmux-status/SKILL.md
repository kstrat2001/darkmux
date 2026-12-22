---
name: darkmux-status
description: Quick check of what local LLM configuration is currently loaded — which models, which context lengths, and which darkmux profile (if any) it matches. Run this before dispatching a task to see what is resident, or to confirm what a dispatch left loaded.
user_invocable: true
allowed-tools: "Bash(darkmux:*)"
---

# Status

## Step 1 — Run

```bash
darkmux machine status
```

## Step 2 — Interpret

Output shape:

```
registry: /Users/<you>/.darkmux/profiles.json

darkmux-managed (N):
  <identifier>   ctx=<num>   <size>   <status>
  ...

user state (N):
  <identifier>   ctx=<num>   <size>   <status>
  ...

matches profile(s): <name1>, <name2>
```

`darkmux-managed` is what darkmux loaded; `user state` is what the user loaded, which darkmux never unloads. When darkmux runs an engine server (Tensorfold or Flint), a `darkmux engine servers (N):` section lists it between the two.

The last line reads `matches no registered profile` if the loaded state doesn't match any defined profile.

## Step 3 — Report

Tell the user:
- Which models are loaded and at what context length
- Which profile is currently active (if any)
- If no profile matches, suggest the closest one or invite them to define a custom profile

## Notes

- Status is read-only and never modifies state.
- If `darkmux` is not installed, the user can `cargo install --path .` from the darkmux repo.
