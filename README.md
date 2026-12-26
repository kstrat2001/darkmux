<p align="center">
  <picture>
    <source media="(max-width: 600px)" srcset="docs/media/hero-mobile.svg">
    <img src="docs/media/hero.svg" width="880" alt="darkmux, the AI runtime built for Apple Silicon. A mission to fix a failing test goes into darkmux, a coder writes the fix, a reviewer checks it, a record keeps the machine, model and role, and the mission stops for you to read the diff and ship it.">
  </picture>
</p>

<p align="center">Run a crew of local models on the Macs you own, give them real engineering work, and see everything they did.</p>

<p align="center">
  <a href="https://darkmux.com/demo">Demo</a> ·
  <a href="https://darkmux.com/guide/">Guide</a> ·
  <a href="https://evals.darkmux.com">Evals</a> ·
  <a href="https://muxbot.darkmux.com">Mux Bot</a>
</p>

<p align="center">
  <a href="https://github.com/kstrat2001/darkmux/actions/workflows/ci.yml"><img src="https://github.com/kstrat2001/darkmux/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/kstrat2001/darkmux/releases"><img src="https://img.shields.io/github/v/release/kstrat2001/darkmux" alt="Release"></a>
  <a href="https://github.com/kstrat2001/darkmux/actions/workflows/quality.yml"><img src="https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/kstrat2001/darkmux/badges/coverage.json" alt="Coverage"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="License: MIT"></a>
</p>

```bash
brew install kstrat2001/tap/darkmux
```

Free and open source. Code the models write runs in a sandbox on your Mac: [what it covers](#before-you-run-it).

## See it work

```console
$ darkmux init
$ darkmux radio "do you have a brain?"
```

> **radio:** No biological brain. I'm a local inference engine running on your MacBook-Pro, backed by LMStudio and a handful of quantized models. No synapses, just tensors—processing your inputs on your hardware, not the other way around.

A real answer from a 35B model on an M5 Max. `radio` takes plain text: ask it something, or say what you want done.

[![The darkmux viewer, fleet view, on the demo fleet: 1,743,918 tokens in 24 hours across 12 dispatches, with three Macs, one of them processing a prompt.](docs/media/fleet.png)](https://darkmux.com/demo)

`darkmux serve` gives you this view of your Mac. [Join your other Macs](https://darkmux.com/guide/fleet.html) and it shows them all, and [Tailscale](https://darkmux.com/guide/always-on-hub.html) puts it on your phone. **[Click through the demo](https://darkmux.com/demo)**, with nothing to install.

## Three ways in

| You want to | Start with | What you get |
|---|---|---|
| Put local models to work on your code | **darkmux** (this repo) | Missions, a crew of roles, a lab and a live view of your fleet, from the command line, your editor or your coding agent. |
| Show how your model or engine performs | **[darkmux evals](https://evals.darkmux.com)** | Real tasks with public graders. Run them on your Mac, [submit the results for review](https://darkmux.com/guide/share-runs.html), and compare pass rate and speed by model, engine, quant and chip. |
| Make something with AI, with no terminal | **[Mux Bot](https://muxbot.darkmux.com)** | Build a website or a book by chatting with a bot. The AI runs on your Mac, and nothing changes until you tap Approve. Coming soon to the App Store; the [source](https://github.com/kstrat2001/muxbot) is open now. |

Building your own app? Mux Bot runs on the same [client API](docs/CLIENTS.md) you can use.

## Why darkmux

- **Your memory, managed.** darkmux loads and unloads models to fit your unified memory, and shows what each one is holding, including models you loaded yourself.
- **A crew, not one model.** A coder, a reviewer, a crawler: each role gets the model that suits it, local or hosted. You choose.
- **You decide what ships.** A coding mission runs as a task graph, then stops for you to read the diff.
- **Reviews your changes.** The review mission checks a diff rule by rule and prepares inline comments for the pull request.
- **Several Macs, one fleet.** Send a job to another Mac on your tailnet, and watch all of them in one place.
- **Measured, not guessed.** `darkmux lab run` records time, every turn, and whether the work passed its checks. Change one setting and measure again.
- **Every job leaves a record.** Which machine, which model, which role. An optional hash-chained audit log detects most later edits ([known gaps](SECURITY.md)).

## The proof

[![The darkmux evals chart: pass rate against speed for local models on Apple Silicon, by engine and machine, with Claude models as a baseline.](docs/media/evals-chart.png)](https://evals.darkmux.com)

Local models doing real tasks on real Macs, with Claude as the baseline. This is a snapshot from December 26, 2026; **[see the live chart](https://evals.darkmux.com)**.

darkmux grew out of measurements published as they happened, in the Genesis series:

- **[Genesis I](https://darklyenergized.substack.com/p/can-a-35b-local-model-write-your):** *Can a 35B local model write your unit tests?* Sweep the field, keep what works.
- **[Genesis II](https://darklyenergized.substack.com/p/part-2-charting-the-wake):** *Charting the Wake.* Configuration drift around the model matters more than the model.
- **[Genesis III](https://darklyenergized.substack.com/p/darkmux-genesis-iii-hybrid-by-design):** *Hybrid by Design.* What the operator–orchestrator–local-stack continuum looks like once it survives contact with real work.

## Set up

You need one engine with one model: a local server or a hosted seat. `darkmux init` finds the engines already on your Mac. Work runs in macOS's own sandbox, with no Docker needed; on first use darkmux downloads a pinned, checksum-verified Node.js for it. Linux, Docker, building from source and updating are in [docs/OPERATIONS.md](docs/OPERATIONS.md), and the [guide](https://darkmux.com/guide/) covers the rest.

```bash
darkmux init                          # config, profiles and agent skills
darkmux doctor                        # checks engines, models, sandbox and memory
darkmux profile scan                  # LM Studio models no profile covers yet
darkmux dispatch coder --workdir . "add a smoke test for src/lib.rs"
darkmux radio "review this branch"    # reviewed by a local crew (asks first)
darkmux serve                         # the live view, at http://localhost:8765
```

`--workdir .` lets the coder edit this folder. In a normal git checkout it can edit files but cannot commit unless you add `--workdir-git-writable`. Without `--workdir`, it works in an empty temporary folder.

## Where the models run

One machine can mix engines, and each role in your profiles names its own. Every engine marked tested has published eval runs made with darkmux, passes and failures both.

| Engine | How darkmux uses it | Tested |
|---|---|---|
| [LM Studio](https://lmstudio.ai/) | Loads and unloads models at the context each profile declares, within the machine's memory budget, and starts its server when it is off. | ✅ [MLX runs](https://evals.darkmux.com/runs?engine=lm-studio-mlx-on-macos), [llama.cpp runs](https://evals.darkmux.com/runs?engine=lm-studio-llama-cpp-on-macos) |
| [Tensorfold](https://tensorfold.dev/) | Starts and stops the server. Set it up with `darkmux init --add-engine tensorfold`. | ✅ [runs](https://evals.darkmux.com/runs?engine=tensorfold-metal-on-macos) |
| Flint, by [Recursive](https://recursive.com/) | Starts and stops the server. Set it up with `darkmux init --add-engine flint`. | ✅ [runs](https://evals.darkmux.com/runs?engine=rec-mlx-on-macos), listed as `rec` |
| [Genie](https://github.com/gpustack/genie), by GPUStack | You start the server, darkmux sends it work. | ✅ [runs](https://evals.darkmux.com/runs?engine=genie-metal-on-macos) |
| [Splash](https://github.com/incoai/splash) | You start the server, darkmux sends it work. | ✅ [runs](https://evals.darkmux.com/runs?engine=splash-mlx-on-macos) |
| [mlx-serve](https://github.com/ddalcu/mlx-serve) | You start the server, darkmux sends it work. | ✅ [runs](https://evals.darkmux.com/runs?engine=mlx-serve-mlx-on-macos) |
| [`mlx_lm.server`](https://github.com/ml-explore/mlx-lm) | You start the server, darkmux sends it work. | ✅ [runs, on Linux](https://evals.darkmux.com/runs?engine=mlx-lm-honeykrisp-vulkan-mesa) |
| Claude (the Messages API) | Hosted. Staffs any seat, with prompt caching on every turn ([guide](https://darkmux.com/guide/claude.html)). | ✅ [runs](https://evals.darkmux.com/runs?engine=anthropic-api) |
| Any other OpenAI-compatible server, local or hosted | Sends it work the same way. | No published runs yet |

For a server you start yourself, `darkmux init --engine-url <url>` records it as the machine's engine, so a machine without LM Studio needs no hand-edited config.

A machine with no local models still runs full reviews on hosted seats. `darkmux doctor` checks that the machine's engine answers and names any installed engine not yet configured. Design and status: [docs/architecture/ENGINES.md](docs/architecture/ENGINES.md).

## Honest limits

- **Managed engines: LM Studio, Tensorfold and Recursive's Flint.** darkmux loads, starts, stops and budgets memory for those three. Any other OpenAI-compatible local server runs work as an endpoint ([which ones are tested](#where-the-models-run)), but darkmux does not load models on it or count what it holds against the machine's memory; Ollama and llama.cpp have no dedicated backend ([#316](https://github.com/kstrat2001/darkmux/issues/316)).
- **Developed and dogfooded on Apple Silicon.** Linux compiles and passes CI's fleet tests, but nobody dogfoods it yet; Intel Mac is untested.
- **Built to be driven by a frontier orchestrator** (Claude Code or equivalent). Standalone CLI use works for scripting; orchestrator-driven is the design.
- **One operator, their own machines.** Not team tooling, not multi-tenant: a few Macs on a tailnet you trust. That's a focus, not a fence.

## Before you run it

darkmux orchestrates AI tools that execute on your machine. It drives the model servers on your machine (LM Studio, Tensorfold, Recursive's Flint, or one you run) and, on dispatch and in lab mode, runs AI-generated code in a sandbox that isolates its workspace but is **not a hardened security boundary**. AI agents can behave unexpectedly; use darkmux on a machine where that is acceptable. Performance numbers here and in the articles were measured on the author's hardware and will differ on yours. See [DISCLAIMER.md](./DISCLAIMER.md). MIT licensed, no warranty.

## Status

**v5.15.0** on the [Homebrew tap](https://github.com/kstrat2001/homebrew-tap), moving fast: breaking changes ship clean with migration notes, and every release is dogfooded on real work before it tags. Full history: [CHANGELOG.md](CHANGELOG.md).

## Security

Single-operator, local-first. Keep `darkmux serve` on loopback and treat AI-generated code like any untrusted script. Threat model and private reporting: [SECURITY.md](./SECURITY.md).

## License

MIT · Kain Osterholt · [@DarklyEnergized](https://x.com/DarklyEnergized) · Darkly Energized LLC

---

*Claude and Claude Code are trademarks of Anthropic PBC. LM Studio is a trademark of Element Labs Inc. darkmux is affiliated with neither.*
