---
name: darkmux-add-machine
description: Walk an operator through joining a new machine (a Mac, or Linux such as Omarchy) to an existing fleet of darkmux machines. Read + propose pattern — operator runs every command. Configures the machine id, fleet mode and hub Redis on the new machine, registers it in the operator's other-machines' rosters, and runs a smoke test to confirm cross-fleet flow records land. Sibling to darkmux-bootstrap (first-time setup); use this when the operator already has a fleet running and is adding the Nth machine. (#176)
user_invocable: true
allowed-tools: "Bash(darkmux:*),Bash(lms:*),Bash(echo:*),Bash(env:*),Bash(ls:*),Bash(ping:*),Bash(nc:*),Read"
---

# Darkmux add machine

This skill walks the operator through adding a new machine (a Mac, or Linux such as Omarchy) to an existing fleet of darkmux machines. It's the sibling of `darkmux-bootstrap` (first-time setup) — use this skill when:

- The operator already has 1+ machines running darkmux successfully
- A coordinator (Redis-running machine) is reachable on the operator's tailnet
- The operator wants this new machine to participate in cross-fleet dispatch / observability

The skill is **read-and-propose** throughout — operator runs every state-mutating command. The skill surfaces the implications and validates the configuration.

## Important — what this skill assumes about the operator's fleet

Before walking through join, confirm the operator's mental model lines up with what's about to happen:

- **Per-machine roster.** Each machine has its OWN `~/.darkmux/fleet.json`. Adding this new machine to the fleet means: (a) configure this machine's settings + roster to know about its peers, AND (b) run `darkmux machine add <this-machine-id>` on EACH of the operator's other existing machines so they see it too. Cross-machine roster replication is filed as [#280](https://github.com/kstrat2001/darkmux/issues/280) but not yet shipped — for now, the per-machine roster is the operator's hand-managed reality.
- **Tailnet trust boundary.** darkmux assumes everyone reachable on the same hub Redis is the same operator. No per-machine auth beyond the mesh VPN (Tailscale, etc.). See [README — "Honest limits"](https://github.com/kstrat2001/darkmux#honest-limits).
- **Work goes machine to machine, and only to machines that trust the sender (#2916).** `darkmux dispatch <role> --profile <profile>@<machine>` is sent straight to that machine's fleet listener with the fleet token (the serve token, one value on every machine), and the machine resolves `<profile>` against its own registry (the `--machine` flag is gone in 5.0). The receiver runs it only if its own allow-list (`darkmux machine trust <sender> --profiles ... --roles ...`, run ON the receiver) names the sending node as the tailnet reports it, and only for a profile in that entry's scope. There is no shared work queue any more; Redis carries flow records only.

Tell the operator these points up-front, then continue.

## Requirements at a glance

A machine is a working fleet member when ALL of these hold. Check them in this order; each step below establishes one, and a skipped one fails silently (records still flow, so the machine looks joined):

1. **Tailnet.** This machine and the hub reach each other by Magic DNS name (`tailscale ping <hub>`).
2. **Flow to the hub.** `fleet.mode peer`, `redis.enabled true`, `redis.host <hub>`, and a unique `machine_id` (Step 4). Proof: a `darkmux flow note` shows up in the hub's viewer.
3. **Roster, both ways.** This machine's roster lists the hub (and itself), and every other machine's roster lists this one, each by `machine_id` and tailnet DNS name (`darkmux machine add`). Without it this machine's view is a single-machine fleet, and the others never show its card.
4. **The fleet token, on every machine, even one that only watches.** A machine reads its peers' machine cards from their fleet listeners, and a listener refuses a card request without the shared token. So the token is what makes the hub row show its card and the HUB badge, not only what lets work cross machines. macOS: Keychain item `darkmux-serve-token` (the operator stores it with `security add-generic-password -U -a "$USER" -s darkmux-serve-token -w`, which prompts for the value) plus `darkmux config set serve.token_keychain true`, without which darkmux never reads the item. Linux: `DARKMUX_SERVE_TOKEN` in the daemon's environment (a systemd drop-in, Step 9), since there is no Keychain.
5. **A running daemon.** `darkmux serve` under launchd (macOS) or a systemd user unit with linger (Linux), restarted after any config or token change: it reads both once at start.
6. **Only to take work:** this machine's own fleet listener on, and trust entries for its senders (Step 10).

Proof that 3–5 hold: `darkmux machine list` shows the hub `live` with its card (models, profiles), the viewer shows the HUB badge on it, and the daemon log has no "token is missing or does not match" refusals.

## Step 1 — Confirm prerequisites on this new machine

```bash
darkmux --version
lms --version              # only if LM Studio is this machine's engine
darkmux doctor 2>&1 | head -30
```

What we need:

- `darkmux --version` returns. If not, point the operator at "Install" in the README (`brew tap kstrat2001/tap && brew install darkmux`, or `cargo install --path .` from a source checkout); pause this skill until the binary works.
- `lms --version` returns, when LM Studio is this machine's engine. A machine on another engine, or on hosted endpoints only, doesn't need it.
- `darkmux doctor` runs and prints a banner. It will likely report several `⚠` lines (Redis not configured, etc.) — that's expected pre-join state. We're about to fix those.

Report the state back to the operator; don't continue until darkmux (and `lms`, when it is the engine) is alive.

## Step 2 — Get the fleet coordinator details from the operator

Ask: *"Which machine is your fleet's hub (the Redis-running machine)?"*

Need from the operator:

- **Coordinator's reachable address** — prefer its Tailscale Magic DNS name (e.g. `studio.your-tailnet.ts.net`) over its bare tailnet IP (`100.x.y.z`): a machine that later sits behind `tailscale serve` routes by Host header, so a roster entry pointing at the bare IP gets Tailscale's own 404 even though the daemon is healthy (#1849) — the DNS name works in both setups. (The raw Redis reachability check below accepts either form; the DNS-name preference matters for the `machine add --address` step in Step 7.)
- **Whether the hub's Redis has a password.** A tailnet-bound hub often has none. If it has one, the operator stores it themselves in Step 4; never ask for it in chat.
- **Existing fleet machine ids** — so we can pick a non-colliding id for this new machine. Operator can run `darkmux machine list` on their coordinator to print these; or if this skill has reachable Redis, `XRANGE darkmux:flow - + COUNT 1000` would show recent provenance fields.

If the coordinator is reachable from this machine right now:

```bash
ping -c 2 <coord-addr>
nc -zvw1 <coord-addr> 6379
```

Both should succeed. If `nc` says "refused" or times out — the operator's tailnet routing isn't set up correctly for this machine. Pause the skill; this is a tailnet config issue, not a darkmux one.

## Step 3 — Pick this machine's machine_id

A logical fleet name — short, distinguishable, operator-readable in flow records and the topology UI. Examples: `studio`, `laptop`, `mini-1`, `m5-max`, `office-pi`.

Ask the operator for their proposed id. To cross-check it against the existing fleet, the operator runs `darkmux machine list` on their coordinator and reads the existing ids.

If the proposed id collides with an existing machine — pause; ask for a different one.

## Step 4 — Configure this machine

The operator runs:

```bash
darkmux config set machine_id <picked-in-step-3>
darkmux config set fleet.mode peer
darkmux config set redis.enabled true
darkmux config set redis.host <coord-addr>
```

(`redis.port` too, when the hub's Redis is not on 6379.) These live in `~/.darkmux/config.json`, which every darkmux command and the daemon read; a running daemon needs a restart.

If the hub's Redis has a password, it never goes in `config.json`, a shell rc file or a command line:

- **macOS:** the operator stores it in the Keychain with `security add-generic-password -a "$USER" -s darkmux-redis -w`, which prompts for the value. darkmux reads it from there.
- **Linux:** there is no Keychain, so the full URL goes in `DARKMUX_REDIS_URL`. Give it to the daemon in an owner-only systemd drop-in, the same shape as the token drop-in in Step 9. A shell that runs darkmux needs it too: export it from an owner-only file (`chmod 600`) that the shell sources.

Audit is not configured here; that is the `/darkmux-enable-audit` skill, only if the operator wants the hash-chained audit log.

## Step 5 — Verify with `darkmux doctor`

```bash
darkmux doctor -v
```

Look for these lines in the output (now `✓` after step 4):

- `machine_id` — should report your id, `(from config.json machine_id)`
- `flow sink health` — Redis sink should now be `✓` (the test connect to the coordinator succeeded; this is the check that covers Redis reachability)

If `flow sink health` is `⚠`, re-check `redis.host` and the stored password. The most common errors: wrong password, wrong host, tailnet not routing.

## Step 6 — Add this machine to the local roster

```bash
darkmux machine add <this-machine-id> --address <this-machine-tailnet-dns-name>
```

This registers the new machine in its OWN roster. Two rules, both enforced:

- **The id is this machine's `machine_id`** — the exact name `darkmux doctor -v`'s `machine_id` row printed in Step 5. That one name is what flow records, presence and the roster join on; an entry under any other name shows up in `darkmux doctor` as `roster identity` drift. When the id matches, `machine add` also records this machine's hardware identity on the entry.
- **The address is the tailnet DNS name, never `127.0.0.1`.** Other machines read this roster (the daemon serves it to every viewer on the tailnet), and a loopback address reaches whichever machine reads it. `machine add` refuses a loopback address; `tailscale status` prints this machine's DNS name.

Verify:

```bash
darkmux machine list
```

Should show one entry — this machine, marked as this machine, with its card built locally (so it reads live even though the daemon binds loopback). The DNS name in the ADDRESS column is what OTHER machines dial; `machine list` run on a peer is where that address gets tested.

## Step 7 — Tell the OTHER machines about this new one

This is the hand-coordinated step the cross-machine state issue ([#280](https://github.com/kstrat2001/darkmux/issues/280)) will close. For now: on EACH of the operator's existing machines, run:

```bash
darkmux machine add <new-machine-id> --address <new-machine-tailnet-dns-name>:8765
```

`<new-machine-id>` is the SAME id this machine's `darkmux doctor -v` prints on its `machine_id` row — not a nickname. A roster entry under another name does not join this machine's records or presence.

The `<new-machine-tailnet-dns-name>` is THIS machine's Tailscale Magic DNS name (operator can find via `tailscale status` on this machine, or the Tailscale admin console). Prefer the DNS name over the tailnet IP: a machine that later sits behind `tailscale serve` routes by Host header, so a roster entry pointing at the bare IP gets Tailscale's own 404 even though the daemon is healthy — the DNS name works in both setups. A raw `host:port` is fine only for a daemon bound directly to a non-loopback address (no `tailscale serve` in front of it).

Surface this clearly to the operator:

> Adding a peer to a fleet currently requires running `machine add` on every existing fleet member's machine. Cross-machine roster replication is filed as #280 and will close that loop. For now, walk over to each of your other Macs and run `darkmux machine add <this-id> --address <dns-name>:8765` once.

## Step 8 — Smoke test: cross-fleet flow record

Confirm this machine writes flow records that the rest of the fleet sees:

```bash
darkmux flow note --text "hello from <this-machine-id>"
```

(If `darkmux flow note` doesn't exist on the operator's darkmux version, use `darkmux doctor` instead — any darkmux command that writes a flow record works for the smoke.)

Then on the operator's coordinator (or any other fleet member):

```bash
# That machine's daemon Redis-aggregates the whole fleet, so the new
# machine's records show up here (needs `darkmux serve` running there).
# Loopback, so the port is THAT machine's serve.port — 8765 unless it set
# one; `darkmux doctor` run there prints the resolved value.
curl -s "http://127.0.0.1:8765/flow/$(date +%F)"
```

The new machine's `machine_id` should appear in the recent flow records. If yes, the new machine is joined. Run `darkmux flow tail` to follow it live, or read `~/.darkmux/flows/$(date +%F).jsonl` directly.

## Step 9 — Optional: start the daemon as a service

For machines that should run `darkmux serve` (the daemon) continuously — typically the always-on member:

- Operator-managed via `launchd` on macOS (the operator's call; not opinionated by darkmux)
- On Linux, a systemd user unit, plus linger so it runs without a login. Propose; the operator runs:

  ```bash
  mkdir -p ~/.config/systemd/user
  printf '[Unit]\nDescription=darkmux serve daemon\nAfter=network-online.target\n\n[Service]\nExecStart=%%h/.cargo/bin/darkmux serve\nRestart=on-failure\n\n[Install]\nWantedBy=default.target\n' > ~/.config/systemd/user/darkmux-serve.service
  systemctl --user daemon-reload && systemctl --user enable --now darkmux-serve
  sudo loginctl enable-linger "$USER"
  ```

  The fleet token (requirement 4) goes in an owner-only drop-in, never a shell rc file or `config.json`:

  ```bash
  mkdir -p ~/.config/systemd/user/darkmux-serve.service.d && (umask 077; printf '[Service]\nEnvironment=DARKMUX_SERVE_TOKEN=<fleet token>\n' > ~/.config/systemd/user/darkmux-serve.service.d/fleet-token.conf) && systemctl --user daemon-reload && systemctl --user restart darkmux-serve
  ```

  The operator types the token; the skill never prints or writes it.
- Or: just `darkmux serve` in a foreground terminal for transient use

The skill does NOT auto-create the launchd plist or the systemd unit — operator-sovereignty; system services are the operator's territory.

## Step 10 — Optional: let other machines send this one work (#2916)

Only if the operator wants this machine to RUN work other machines send it. Propose, operator runs, on THIS machine:

```bash
darkmux machine trust <sender-machine-id> --profiles <profile>[,...] --roles <role>[,...]   # node resolved via tailscale, never typed
darkmux config set fleet.listener.enabled true                             # port 8766 unless fleet.listener.port says otherwise
brew services restart darkmux
darkmux doctor -v 2>&1 | grep -i fleet
```

**Tailscale Serve is not part of joining the fleet.** The fleet listener binds this machine's tailnet address by itself. Serve only matters if the operator wants to open this machine's viewer from another device. Then use `tailscale serve --bg --http=<port> http://127.0.0.1:<serve.port>` (plain HTTP, tailnet-only, no tailnet settings to change). Never propose `--https` unless the operator asks: it needs the tailnet HTTPS-certificates setting, which publishes the machine name. Never propose Funnel: it exposes the daemon to the internet.

Needs the fleet token (Keychain item `darkmux-serve-token` on macOS with `serve.token_keychain` on, `DARKMUX_SERVE_TOKEN` in the daemon's environment on Linux; the same value as on the sender), which requirement 4 has already set. On Linux, restart the daemon with `systemctl --user restart darkmux-serve` in place of `brew services restart darkmux`. The `fleet` doctor rows should read: token resolves, identity names this machine, listener listening on its tailnet address, and the sender listed with its scope. Never propose a profile that runs on the utility model: it is refused anyway, since utility work never crosses machines.

## Idempotency note

If the operator re-runs this skill on an already-joined machine, the early checks (`darkmux doctor -v` showing `machine_id ✓`, `flow sink health ✓`, etc.) will surface the existing state. The skill should recognize this and ask:

> This machine looks already joined as `<existing-id>`. Did you mean to re-configure, or is this a different machine being added to the same fleet?

If re-configuring, continue from the step the operator names. If a different machine, the operator misread the prereqs — pause and clarify.

## What this skill does NOT do

- **Install darkmux** — that's "Install" in the README; this skill picks up after `darkmux --version` works.
- **Set up Tailscale or any other mesh VPN** — that's the operator's tailnet, separate from darkmux. The skill assumes the operator already has a tailnet that reaches the coordinator.
- **Replicate operator state across machines** — profiles, missions, phases, audit logs all stay local. Cross-machine state is the [#280](https://github.com/kstrat2001/darkmux/issues/280) work.
- **Configure LMStudio or download models** — that's a sibling story; the operator does this from their normal LMStudio workflow.

## Composes with

- `darkmux-bootstrap` — first-time setup; use that on the operator's FIRST machine; this skill on every subsequent one
- `darkmux-enable-audit` — opt-in hash-chained audit sink (after this skill completes)
- [#280](https://github.com/kstrat2001/darkmux/issues/280) — cross-machine roster replication (will eliminate step 7's manual fanout)
- [#2916](https://github.com/kstrat2001/darkmux/issues/2916) — secure machine-to-machine work submission (replaced the #590 Redis work queue); `profile@machine` addresses are its next stage
