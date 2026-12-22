---
name: darkmux-list-stacks
description: List the profiles (stacks) available in the darkmux registry — names, descriptions, models with their context lengths, and the endpoints they run on. Use this to discover the stack names available to run a dispatch against. The default stack is marked.
user_invocable: true
allowed-tools: "Bash(darkmux:*)"
---

# List stacks

ARGUMENTS: none — this skill takes no arguments.

## Step 1 — List

```bash
darkmux profile list
```

## Step 2 — Output shape

```
registry: /Users/<you>/.darkmux/profiles.json

balanced (default)
  Mid-range tasks. Predictable behavior across mixed workloads; compaction runs on the machine's internal.utility model.
  - default    <model-id> @ ctx 100000

deep
  Long agentic tasks. Maximum worker context for fewer compactions.
  - default    <model-id> @ ctx 200000

hosted-frontier
  A model on an endpoint darkmux only sends requests to.
  - default    <model-id> @ endpoint `<endpoint-id>`

endpoints
  - <endpoint-id>: unmanaged @ <host>
```

`default` on a model row marks the profile's default model; a profile's other models have a blank there. The compaction model is not listed: it is one per machine, `internal.utility` in the registry.

## Step 3 — Suggest follow-ups

Surface the list to the user, then offer:

- "Name a stack as the `--profile` for a dispatch to run against it"
- "Run `darkmux-status` to see which stack is currently loaded"

## Notes

- "(default)" marks the stack a dispatch uses when no profile is named. Set `default_profile:` in `~/.darkmux/profiles.json` to change it.
- Custom stacks defined in `~/.darkmux/profiles.json` show alongside any reference profiles. The registry is single-file JSON — readable + editable by hand.
- "no profile registry found" means there's no `profiles.json` yet. Suggest `darkmux init`, which writes one.
