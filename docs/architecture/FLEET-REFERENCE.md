# Fleet reference: the listener, trust, seats and the machine card

**Status:** living reference · **Last verified against code:** 2026-12-26

The exact limits, timing rules, refusal codes, card fields and console links behind the [fleet guide](https://darkmux.com/guide/fleet.html). The guide says how to set a machine up; this page says what the code does. If either one disagrees with the code, the code wins.

The examples use two machines: a **laptop** that sends work and a **studio** that receives it.

| Area | Code |
|---|---|
| Listener, connection limits, queue | `crates/darkmux-serve/src/fleet_listener.rs` |
| Checks, refusals, sender side | `crates/darkmux-fleet/src/submission.rs`, `peer.rs` |
| Job shape and version | `crates/darkmux-fleet/src/job.rs` |
| Seats and timing | `crates/darkmux-fleet/src/seats.rs`, `wait_budget.rs` |
| Machine card, fleet view | `crates/darkmux-serve/src/machine_card.rs`, `fleet_view.rs` |
| `darkmux machine list` text | `src/machine_list.rs` |

## 1. The fleet listener

The listener is a second port that `darkmux serve` opens when `fleet.listener.enabled` is on. It binds the machine's own tailnet address on `fleet.listener.port` (default `8766`), never `0.0.0.0` and never loopback. It does not start without a fleet token. A sender dials the host of the roster address on its **own** `fleet.listener.port`, so every machine uses the same port.

It serves two routes, both behind the fleet token and the network identity check:

- `POST /fleet/work`: submit a job.
- `GET /fleet/card`: read this machine's card (section 7).

### Limits

| Limit | Value |
|---|---|
| Connections at once | 32 |
| Connections per peer address | 6 (4 work requests plus 2 card reads, so a peer whose waited jobs hold their connections can still read the card) |
| Work requests in flight per machine, once it is identified | 4 |
| Queued jobs per sending machine | 4 |
| Time to send the request headers | 3 seconds |
| Refusals written to the log | 5 per peer per minute; the rest are counted and reported each minute |

A node that routes a subnet can spread connections over many addresses, so the per-address cap bounds a single address, not a single node. The per-machine cap applies only after the token and identity checks.

A job from another machine is never attributed to one of the receiver's missions: its phase id is dropped.

## 2. What the receiver checks, in order

1. **The fleet token.** It is compared before anything else, so a caller without it never makes the receiver run a command.
2. **The sending node.** The receiver asks Tailscale which node holds the connection (`tailscale whois`). If Tailscale cannot say, or the address is not a tailnet node, the request is refused. A request from the receiver's own node is refused too. A hardware id is never used to decide: every flow record carries one, so any machine could repeat it.
3. **The allow-list**, `fleet.accept_work`. The connection is matched to an entry by the node id `darkmux machine trust` recorded in it. The name an entry is filed under is only a label, so renaming a machine never breaks its trust. The list is read from `config.json` on every request, so `machine trust` and `machine untrust` need no restart.
4. **The receiver's own config.** A job is refused while the receiver's config has a problem that would stop its dispatch.
5. **The job against the entry:** the machine it is addressed to, the role, the image, the workspace, the profile, then the boundary (section 4). The receiver resolves the profile against its own registry, and refuses a name it does not define rather than running its default.
6. **The seat**, under `fleet.busy_policy` (section 5).

A card read stops after step 2. It needs no allow-list entry.

**Checking a route without running anything.** A job sent in `check` mode goes through every gate a real job meets (token, node, allow-list, scope, boundary, seat, version). The answer says what a real job would meet right now, including any refusal. Nothing runs and no seat is taken.

### What an entry grants

- **Roles** (`--roles`): only the roles listed. A role is a tool palette; there is no "any role", and utility roles are refused.
- **Profiles** (`--profiles`): only the profiles listed, on the receiver. A profile that resolves to the receiver's utility model is refused even when it is listed: utility work (compaction, radio routing) always stays on the machine it serves.
- **Images** (`--images`): the job runs on darkmux's own runtime image unless it names one the entry lists.
- **Workspace** (`--workspace true`, default false): the peer may mount any directory under the receiver's darkmux worktrees base, read-write, as the job's workspace. That includes live worktrees that the receiver's own git and test commands later run in, so in effect it lets the peer run code on that machine. The grant covers a path and nothing more: it never authorizes a fetch, a checkout or a push. Handing git work to a peer (#755) gets its own grant, and its checkouts live outside the worktrees base, so this grant cannot reach them. darkmux does not yet exclude worktrees that local missions are using.

`--profiles`, `--roles`, `--images` and `--workspace` each replace the stored value when given again; a flag left out keeps it. A submitted job never mounts the receiver's shared toolchain cache, so nothing it writes is run by the receiver's own later dispatches.

## 3. What the sender checks

Every request that can carry the fleet token goes through the same check first: a `profile@machine` dispatch, `machine status <id>` and `machine resources <id>`, `machine list`, and the daemon's peer mission-graph proxy.

1. Resolve the roster address and ask Tailscale which node is there. If it is not a tailnet node, nothing is sent.
2. Compare that node with the one pinned in the roster. The first contact pins it, as `machine add` does; every later request must reach the same node.
3. Connect to that verified address.

Only this machine's own daemon and loopback (same-host) entries skip the check, for reads only, and those never receive the token, because anything could be listening on a loopback port. That is also why reaching a peer through an ssh tunnel with the token is not supported.

**Text from a peer is cleaned before it is printed.** Control characters, bidirectional overrides and zero-width characters are removed. A field shown in a table or on one line also loses its newlines and tabs and is cut to its column, so a peer cannot print a line of its own.

## 4. The `managed_only` boundary (radio)

When radio sends its full grounding (your config surface, mission board and artifact shelf) to a profile on another machine, the job carries a `managed_only` boundary: it may run only on a model the receiver loads and serves itself.

The **receiver** enforces it against the profile it resolves the name to, when the job arrives and again when a queued job gets its seat. So even when the sender's copy of the card is stale, that context never reaches a profile that has since been pointed at a hosted endpoint. When the receiver refuses at the boundary, radio asks once more with the command catalog and `--help` only, and prints one line saying so.

## 5. Seats, the queue and time

**A seat is one local model.** LM Studio answers one request at a time per model, so a second fleet job for the same model finds the seat busy, while a job for a different model runs beside the first.

**A job on an endpoint the receiver does not manage** runs beside others on that endpoint up to its `limits.concurrent_calls`: `0` for no limit, and one at a time when the endpoint declares none. Jobs on different endpoints never wait on each other.

**Only jobs from other machines are counted.** The receiver's own dispatches are not.

**Engine servers darkmux starts (Tensorfold, Flint)** apply the same policy a second time, for the server and its memory, to local jobs as well as fleet jobs. With `queue`, the dispatch waits there until the running one is done, up to its timeout; with `refuse`, it is answered `busy`.

**`fleet.busy_policy`** decides what happens to a job whose seat is taken:

- `refuse` (the default) answers "busy" at once.
- `queue` holds the job until its seat frees and tells the sender it is waiting.

**A queued job passes every check again when its seat frees.** So `machine untrust`, or removing the sender from the tailnet, also stops jobs already waiting. A daemon restart drops the queue. The daemon reads the fleet token once, at start, so rotating or removing it takes effect at the restart.

### How long a job may wait

| Job | Longest wait for a seat |
|---|---|
| Sent with `--no-wait` | 30 minutes |
| Waited on (the default) | whatever its connection has left after the time its run needs |

One connection lives at most 5,250 seconds: the longest job timeout (3,600), the sandbox's first-use setup (1,230, for pulling the runtime image or fetching a toolchain), the answer's trip back (120), and 300 to wait in. A job's run needs its own timeout, the first-use setup when it is agentic, and the trip back; the sender waits that same time for the answer. A job with a timeout over 3,600 seconds is refused. So is a waited-on job whose run alone cannot fit one connection, and that refusal names the longest timeout that fits.

A job that runs out of time in the queue is answered busy and never runs.

### When the connection ends first

- **A sender that closes its connection while its job is queued** gives up its place within moments.
- **A sender that vanishes without closing it** (a laptop that sleeps, a dropped network) keeps its place until the connection times out. Its job may run if its seat frees first.
- **A connection that drops after the receiver took the job:** the job may still be running there. The sender says so and names the session to follow on the receiver.
- **An agentic run that outlasts the connection:** the timeout bounds a single hosted call, but an agentic run in a container keeps going on the receiver as long as it makes progress. The sender says the answer was lost and names the session to follow.

## 6. Refusals

A refusal carries a sentence for a person and a typed code (`refusal` in the reply) for tools, which read the code and never parse the sentence.

| Code | Meaning | Fix |
|---|---|---|
| `token` | The fleet token is missing or does not match, or the receiver has none configured. | Store the same serve token on both machines. |
| `identity` | "cannot tell which machine sent this request": Tailscale is not answering on the receiver. Or "did not come from a node on the tailscale network": the sender reached it another way, such as the LAN. | Start Tailscale on the receiver and sign in; or use the tailnet DNS name in the sender's roster. |
| `not_listed` | "does not accept work from `<node>`": no allow-list entry. | Run the `darkmux machine trust` command the refusal prints, on the receiver. |
| `role_not_allowed`, `profile_not_allowed`, `image_not_allowed`, `workspace_not_allowed` | "not in the allow-list scope", or a profile that resolves only to the receiver's utility model. | Widen that entry with `darkmux machine trust`, or send something in scope. Utility work is never taken. |
| `profile_undefined` | The receiver defines no such profile or role, or no profile resolves for the role. | Use a profile the receiver defines. |
| `boundary` | The profile runs on a hosted endpoint and the job may go only to a model the receiver serves (section 4), or the receiver does not know the boundary. | Use a managed profile; run the same darkmux version on both machines. |
| `busy` | The seat is taken, the queue is full for this sender, or this sender has too many requests in flight. | Retry when a job finishes, or set `fleet.busy_policy queue`. |
| `seat_changed` | A queued job's profile now runs on a different model than the one it waited for. | Send it again. |
| `version` | The two machines speak different job versions. | See below. |
| `misaddressed` | "this is `<x>`, not `<y>`": the sender's roster points at the wrong host. Or the receiver cannot read its own hardware identity to confirm the job is its own. | Correct the roster entry; or see the `machine uid` row of `darkmux doctor` on the receiver. |
| `self` | The request came from the receiver's own node. | Use the plain profile name, without `@<machine>`. |
| `bad_config` | The receiver's own config must be fixed first, or two allow-list entries name the same node. | `darkmux doctor` on the receiver, then restart `darkmux serve`; or `darkmux machine untrust` all but one entry. |
| `bad_request` | A malformed or oversized request, a timeout too long for one connection, or an allow-list that cannot be read. | The sentence names the cause. |

**Versions.** Both machines must run the same darkmux major version. Within one, the newer machine reads what the older one writes, and an older machine refuses a newer minor by naming both versions. A 5.0 machine sending to a 3.x one gets "not accepting connections" (3.x has no fleet listener). A 3.x machine's `--machine` dispatch waits on a queue no 5.0 machine reads, until its timeout.

**On the sender,** a routed dispatch also writes a `dispatch.route` flow record with `target_machine` and `decision`.

## 7. The machine card

A card is what a machine says about itself. `darkmux machine list`, the viewer and radio read each peer's card from the peer's fleet listener (`GET /fleet/card`), over the verified path in section 3, in parallel, with a short timeout. It never comes from Redis, and there is no fallback to the peer's daemon port.

### What a card carries

- **Specs:** operating system, darkmux version, loaded models, and the RAM the machine reports as available for model residency (`AI-HEADROOM`; not its total free RAM).
- **Profiles,** and whether darkmux manages each one's endpoint: `managed` means darkmux loads the model, `unmanaged` means it only sends requests.
- **Seats,** counting only jobs other machines sent. A seat with no peer job on it may still be busy with the machine's own work, so nothing here says "free".
- **Thermal state and battery gate.**
- **Role:** `fleet_mode` (`standalone`, `hub` or `peer`, from `fleet.mode`), and whether the machine's own `redis.host` is that machine.
- **Fleet defaults,** on the hub's card only (section 9).

Beside the card, the listener says what this caller is allowed to run.

### The table `darkmux machine list` prints

The first row is always this machine, whether or not its roster names it, and its card is built locally. A roster entry that verifies to this machine's own node folds into that row.

| Text | Meaning |
|---|---|
| `LIVE` = `live` / `none` / `?` | From presence, for display only. `none`: no live beat was found, and the peer was asked anyway. `?`: presence is off or unreadable. |
| `accepts from this machine: profiles …; roles …` | What the peer lets this machine run. |
| `does not list this machine` | The peer has no entry for this machine. Its card is still shown. Fix it on the peer with `darkmux machine trust`. |
| `accepts from this machine: unknown` | The peer could not say. |
| `card unavailable (peer <version>; <why>)` | An older darkmux: `no card route`, `unreadable card schema`, or `its card did not parse`. The version is marked `from presence` when the peer did not state it. |
| `answered as <name>` | The address answers with another machine's card, which is not used. |
| `unreachable: <reason>` | See the next table. |

| Reason (JSON) | Meaning |
|---|---|
| `bad_address`, `dns_failed` | The roster address is unusable or does not resolve. Nothing was sent. |
| `identity_unavailable` | The network identity tool is down on this machine. Nothing was sent. |
| `not_on_overlay` | The address is not a tailnet node. Nothing was sent. |
| `pin_mismatch`, `pin_not_saved` | The node is not the pinned one, or the pin could not be written to the roster. Nothing was sent. |
| `listener_off` | The peer's fleet listener did not answer. Turn it on with `fleet.listener.enabled`. |
| `auth_required` | The peer did not accept this machine's fleet token. |
| `refused_by_peer` | The listener could not place this machine on its network, or the request came from its own node. |
| `listener_unavailable` | The listener cannot serve a card now: no token, no identity answer, at capacity, or no answer in time. |
| `bad_answer` | Something other than a card answered. |

The command prints the fix for each reason under the table.

### Where the same view is served

- `GET /fleet/view` on every daemon, cached for 5 seconds. Every reader sees `accepts`; seats go only to this machine or a token holder.
- `darkmux machine list --json` prints the same view.
- With no daemon running here, `machine list` gathers it itself and says this machine's seats, thermal state and battery are not observed.

### Fleet cards in the viewer

A fleet card states only facts about its own machine, so the same fleet reads the same from any server. A layers icon with a count means the machine serves that many profiles to peers it allows; a radio icon means it serves radio. Neither says who may use them.

## 8. Which profiles this machine may use

- `darkmux profile list --machine studio` lists the profiles the studio's allow-list grants this machine, each with the model it runs and its address (`deep@studio`, the form `--profile` takes).
- `darkmux profile list --remote` lists every peer's, grouped by peer.

Both read the peers' cards.

- A peer that grants nothing prints `0 profiles available to this machine`.
- A peer whose card could not be read prints `unreadable` with the reason, and the command exits 1, so a peer that did not answer is never mistaken for one that grants nothing.
- `--machine` with this machine's own name is the plain local list.
- `--json` prints a `peers` list. Each entry is `listed` with its `profiles`, or `unreadable` with a `reason`.

### Console links

| Panel | Link |
|---|---|
| A peer's profiles | `#lens=console&panel=profile-list&opt.machine=studio` |
| A peer's status | `#lens=console&panel=machine-status&opt.machine=studio` |

In the `profile list` panel, a `--machine` token offers this machine and each roster name. The `machine list` panel prints each machine's status as its card words it (idle, dispatch in flight, online with `not streaming` on the next line, not streaming, offline), with the reason after `why:`, and the utility model with whether it is resident.

## 9. The hub

A machine declares itself the hub with `fleet.mode hub`. The fleet card and the machine page show a **HUB** badge on it, and presence beats and `machine.telemetry` records carry the same word.

Only the hub's card carries fleet defaults, for example `darkmux config set fleet.defaults.radio.answerer_profile deep@studio` on the hub. A machine with no setting of its own takes the hub's.

`darkmux doctor`'s `fleet hub` row checks that exactly one machine declares `hub`, and that it is the machine this machine's `redis.host` points at.

The hub's Redis carries `darkmux:flow`, the fleet-wide event log. Every machine writes to it, and any daemon's `/flow` endpoint reads it. The machine samples ride their own stream, `darkmux:flow:telemetry`. Each stream is trimmed to about 10,000 entries by default (`DARKMUX_REDIS_MAXLEN` and `DARKMUX_REDIS_TELEMETRY_MAXLEN`; see [ENVIRONMENT.md](../ENVIRONMENT.md)).

### After the hub was unreachable

Each machine keeps writing its own day files. A long-lived `darkmux serve` probes on a capped backoff and, when the hub answers, sends the records written during the outage, marked `late`. The earliest unsent timestamp is kept in `state/hub-outage.json` under the darkmux root, so it survives a daemon restart and covers records that one-shot commands wrote while the hub was down. Delivery is at-least-once: a record may reach the hub twice, and readers de-duplicate on record identity.

## 10. Who may read a daemon

The [always-on hub guide](https://darkmux.com/guide/always-on-hub.html#viewer) says how to open a daemon's viewer from another device. This is the rule the daemon applies.

**With `serve.read_auth` off (the default),** reads are open to whatever reaches the daemon, token or not. A viewer that is not the machine itself, and holds no token, reads every console panel redacted:

- Addresses, tailnet names and home paths are hidden, as on every read.
- `doctor` still runs every check and shows every row and remedy, but withholds the fleet listener's address, port and busy policy, and the allow-list's entries.
- `config list` withholds every value that names an address, a path, a URL or a credential pointer.
- `flow status` withholds the sinks' directories and the hooks' targets.
- The panel says so in one plain line below the output.

The other reads hide the directories this machine is configured or started with (`--lab-dir`, for example) where they lie outside a home directory. A path that no setting names, such as a checkout on an external volume, is shown as the record has it.

**With `serve.read_auth` on,** any read that is not from the machine itself needs the bearer token. A request counts as the machine itself only when all of these hold:

- It arrives over loopback, from a process of your own user that is not in a darkmux sandbox and is not a container engine's forwarder.
- It carries no header that a proxy adds.
- Its `Host` names the daemon (`localhost`, `127.0.0.1`, `[::1]` or the bound address).

So these all count as remote:

- A request through `tailscale serve`. The connection reaches the daemon on `127.0.0.1`, but Tailscale Serve adds `X-Forwarded-For` (and, for a user-owned node, `Tailscale-User-Login`) to every request it proxies.
- A page rebound by DNS to loopback, which carries the attacker's `Host`.
- A browser that reaches the daemon through a proxy that adds no header, which carries the tailnet name as its `Host`.

A browser loading a page cannot send an `Authorization` header, so with read auth on, a viewer opened from another device gets a 401.

**The limit:** `Host` is set by the client. A non-browser client behind a TCP forward that adds no headers (`tailscale serve --tcp`) can send `Host: localhost` and cannot be told apart from the machine itself. Use the HTTP or HTTPS form of `tailscale serve`, which adds headers, or keep read auth on with a non-loopback `--bind`.

A non-loopback `--bind` is refused unless read auth is on with a serve token.
