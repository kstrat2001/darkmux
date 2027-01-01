# Eval reference

This page is for people who write an eval for `darkmux lab run`, or a tool that reads what a run records
or what `darkmux lab submit` sends. To run a workload and read the result, start with
[the lab guide](https://darkmux.com/guide/lab.html); to share a run, with
[Run an eval and share it](https://darkmux.com/guide/share-runs.html).

The workload, its grader and its roles ship in the fixture's own eval folder. darkmux loads them from the
registered fixture, and the model's sandbox never holds that folder.
[pepper-grinder](https://github.com/kstrat2001/pepper-grinder) is a complete example.

- [The fixture manifest: `.fixture.json`](#the-fixture-manifest-fixturejson)
- [Network](#network)
- [Roles](#roles)
- [The verify command](#the-verify-command)
- [The work gate](#the-work-gate)
- [The grader: `verify.grade`](#the-grader-verifygrade)
- [Grading a kept run again](#grading-a-kept-run-again)
- [What a run records](#what-a-run-records)
- [The submit bundle](#the-submit-bundle)
- [`run stats` flags](#run-stats-flags)

## The fixture manifest: `.fixture.json`

A fixture is a self-contained directory with a `.fixture.json` at its root:

```json
{
  "schema_version": "1.2",
  "name": "demo-tiny-py",
  "version": "1.0",
  "satisfies": "tiny-python-suite@1.0",
  "language": "python",
  "verify_command": "python3 -m unittest discover -s tests",
  "baseline": { "test_count": 5 },
  "required_files": ["src/parser.py", "tests/test_parser.py", "eval/roles/coder.json", "eval/roles/coder.md"],
  "eval_dir": "eval"
}
```

Only `name` is required.

| Key | Meaning |
|---|---|
| `schema_version` | `1.2` means the eval owns its roles, under `eval_dir` ([Roles](#roles)). Absent or lower means the legacy role rule. A value darkmux cannot read is refused. |
| `name` | The registry key. No path separators. |
| `version` | The fixture's version. `darkmux lab doctor` reports when it differs from the registered one. |
| `satisfies` | The requirement this fixture fills, `<name>@<version>`. A workload binds to it with `requires_fixture`. |
| `language` | A hint only. |
| `verify_command` | The command that runs the tests ([The verify command](#the-verify-command)). |
| `baseline` | `{"test_count": N}` turns on [the work gate](#the-work-gate). `N` must be a plain integer: a mistyped one fails the gate on every run, and `darkmux lab doctor` reports it. |
| `required_files` | Files `darkmux lab doctor` checks are present. |
| `eval_dir` | The eval's own folder: one folder name at the top of the fixture. It is never copied into the model's sandbox, and the model's copy of `.fixture.json` does not name it. A manifest that sets it must also set `satisfies`, and schema 1.2 requires it. |

An unknown key is refused. That includes `hash_include` and `hash_exclude`, which older manifests carry:
delete them.

`darkmux lab fixture register` computes and records the content hash, so later drift is detectable. The
hash always leaves out `.git`, `node_modules`, `target`, `__pycache__`, `coverage`, `.coverage`,
`.darkmux-runtime` and `.darkmux-agent`.

`darkmux lab run` reads the fixture's manifest once, before the first run, and leaves the `eval_dir` it
read then out of every run's sandbox. The run's copy of `.fixture.json` loses `eval_dir` and every value that
names a path in that folder, such as a workload in `required_files`, so the model is not told where the grader
is. When a registered fixture's manifest does not load, for any reason, `lab run`
of a workload its eval defines names that fixture and the problem instead of "not found".

## Network

A run of an eval's own workload reaches its model endpoint and no other machine, so a model cannot look up
the eval or its answer. Put every dependency the task needs in the fixture: a package install fails. The
model's own servers on `localhost` work as before. A blocked command says so itself: a connection ends with
"Operation not permitted", a name lookup with "Could not resolve host".

Only Seatbelt (macOS) can hold this today. Landlock filters ports, not addresses, and a Docker container
reaches the model only over a network that reaches the rest too, so under those the network stays open. The
run's `manifest.json` records which it got, as the sandbox was started, in `isolation.network`: `model-endpoint` or `open`. It is absent
when the model ran with no sandbox, as a one-call prompt run does (that model has no tools). The verify
command and the grader have no network in any sandbox, unless `runtime.tests_on_host` puts them on the host.

An endpoint on another machine, or named by anything but `localhost` or an address of this machine, is
dialed by darkmux itself: the runtime reaches a port here, and darkmux carries the bytes unread. The model's
own commands cannot use that port. An endpoint on this machine is different: it is a service of this machine,
so the model's commands can reach it, as they can in any run.

Services already listening on this Mac when the run starts are closed to the model's commands, apart from that
endpoint. One that starts listening during the run is not, because the model's own servers start that way too. So
do not start a proxy, a tunnel or anything else that forwards to other machines while an eval runs: the model's
commands could reach the network through it.

Every eval run starts with an empty package cache of its own, in every sandbox. Nothing one run downloads or
writes there is seen by the next.

## Roles

A lab run is a measurement, so its system prompt is built only from pinned inputs: the eval's own role
files, pinned by the eval's commit, or darkmux's compiled-in role, pinned by the darkmux release. It never
takes anything from `~/.darkmux/roles/`, the preamble override, `identity.md` or the workspace notes, and
it always uses darkmux's compiled-in preamble.

Where a workload bound to a fixture finds its role depends on the schema the fixture declares, not on your
darkmux version.

### Schema 1.2: the eval owns its roles

The role is `<eval_dir>/roles/<id>.json` and `<eval_dir>/roles/<id>.md` (`eval/roles/` when `eval_dir` is
`eval`), and the manifest must declare `eval_dir`.

If either file is missing, is a symlink, is too large, carries an unknown key, or names another id,
`lab run` refuses the workload before any model loads, naming the file. Nothing stands in for it: not a
`roles/` folder at the fixture root, and not darkmux's built-in role of the same id. Because the files sit
in the eval folder, they never reach the model's sandbox.

darkmux 5.0 through 5.8 refuse a schema 1.2 fixture at `lab run`'s preflight ("written by a newer darkmux
... Upgrade darkmux"), though `lab fixture register` accepts it, so a 1.2 eval never runs there on the
home folder's roles.

### Schema below 1.2, or none: the legacy rule

Every eval published before 1.2 keeps running:

- If the fixture carries `roles/<id>.json` and `.md` at its root, the run uses them, with the same checks.
  That folder is copied into the sandbox, so the model can read it.
- Otherwise the run uses darkmux's compiled-in role. A role found in neither place is refused, naming it.
- A legacy fixture that carries `<eval_dir>/roles/<id>.*` is refused too, because those files would never
  be read: declare `"schema_version": "1.2"`.

### Rules for both

- Names are matched exactly, on every OS: `ROLES/` or `Coder.md` is not `roles/coder.md`, even on macOS,
  whose filesystem would open it. An `eval_dir` the checkout holds only under another case (`Eval/` for
  `eval`) is refused.
- A `schema_version` darkmux cannot read (`" 1.2"`, `"v1.2"`, `"1.2-rc1"`) is never read as the legacy
  rule: `lab run` and `lab fixture register` refuse it, and `lab doctor` and `darkmux doctor` report it,
  each naming the file and the value.
- A workload bound to no fixture runs on darkmux's compiled-in role.
- `lab run` reads the role once, before the run starts, and every dispatch of that run uses those bytes, so
  nothing the run writes into its sandbox can change the role it sends.
- Model selection is not pinned yet: it still reads the skill manifests a role names from
  `~/.darkmux/skills/`.

## The verify command

The verify command runs the tests the model wrote, so it runs in the sandbox `runtime.sandbox` names, with
only the run's own folder and no network. Under `docker` that is a container (the workload's `image`, else
the darkmux runtime image) with the folder at `/workspace`. A fixture whose tests need a tool the runtime
image lacks names its own `image`.

`${SANDBOX_DIR}` in the command names the folder. The command's shell expands it (and `${SANDBOX}`) from
its environment, so quote it (`cd "${SANDBOX_DIR}"`) and any path works.

The operator can run the tests on the machine itself, as their own user, with `runtime.tests_on_host true`.
That is for fixtures and models they trust; `darkmux doctor` warns while it is on.

## The work gate

For a write-the-tests workload, "the suite still passes" says very little on its own: a run that made
zero edits passes it too. A fixture that declares `baseline.test_count` turns on the work gate (run manifest
`schema_version` 6), which reports `passed: true` only when:

- the model changed the sandbox. darkmux hashes it after its own setup (`setupContent`, `sandboxSeed`) and
  again before the verify command, so what either of them writes is not counted as the model's work;
- the suite now has more **passing** tests than the declared baseline. More tests is not enough: a model
  that neuters its own failing test with `.skip` or `.todo` gets no credit for it;
- the verify command itself is unaltered from the fixture's.

The passing count is read from the last complete summary `node --test` printed. A summary-shaped block that
a test prints earlier in the output, or to stderr, is not read.

`manifest.verify` then carries a `work_gate` evidence block beside `{passed, details}`: `tests_total`,
`tests_passed`, `tests_added`, `tests_failed`, `tests_skipped`, `tests_todo`, `sandbox_changed`,
`coverage_pct`, `coverage_min_pct` and `command_tampered`.

## The grader: `verify.grade`

A workload can declare a grader, and a run then passes only when every check does. Each check quotes the
prompt sentence it grades, and the grader refuses to run a check whose sentence is not in the prompt word
for word.

The grader's suite runs execute where the verify command does: in the sandbox `runtime.sandbox` names, on a
copy of the run's `sandbox/` folder with no network, unless `runtime.tests_on_host` puts them on the
machine as its user.

### The checks

`run_finished` always runs; each of the others runs when the workload declares it. The examples are
pepper-grinder's, whose untouched suite already passes (14 tests).

| Check | Passes when |
|---|---|
| `run_finished` | The model stopped on its own: the runtime says `stop`. An error, an escalation or a turn limit is not a finish. |
| `scope` | Only allowed files changed. In pepper-grinder `src/`, `test/portability.test.js` and every other existing file are unchanged, nothing is deleted, and new tests go in new files under `test/`. |
| `suite` | The grader's own run of the tests on a copy, read from a JUnit report, is green, with more passing tests than the baseline, and every test the untouched fixture passes still passes by name. |
| `portable` | The suite is green from a second copy at another path. |
| `style` | New test files contain what the prompt asks for. In pepper-grinder: `node:test`, `node:assert/strict`, `describe` and `it`. |
| `behaviors` | The run's tests go red for every planted bug and stay green on edits that change no behavior ([below](#planted-bugs-and-harmless-edits)). |
| `reply_required` | The run ended with a final reply. Its content is not graded. |

The grader's run counts every test it ran, an eval's hidden checks included. An eval with hidden checks
should not declare `suite.more_than_baseline`, which would count them as added tests. The `tests_added` a
run records comes from the run's own verify command, which never sees hidden checks.

**Skipped and `todo` tests.** A test the report marks skipped counts as skipped even when it also reports a
failure, as a failing `todo` does in Node: it is neither a failure nor a pass, and on its own it does not
catch a planted bug. One exception: a `todo` that throws after it has returned, from a timer for example,
makes Node report its whole file as failed, and that counts as a failure.

**When a run of the result's suite gives no verdict.** The result's own tests run under the grader, so they can
stop it, delete its report or make it end with any exit code. A run that leaves no readable report, or ends red
with a report that names no failing test, therefore never shows by itself that the grader failed. darkmux then
runs the untouched fixture's suite once more, where none of the model's code runs. That happens at most once in a
grading (for the edited copies of the next section, after the last of them), and no copy of the result runs twice:

- The fixture's suite gives a verdict, as it did at the start: the result fails. The record says the result's
  tests stop the grader, or, when there is a whole report, that the suite ends red and names no failing test.
  For a planted bug, a run with no verdict counts as caught.
- The fixture's suite gives no verdict either: the run **could not be graded**. Its record says so and names the
  command that grades it again, and `lab submit` refuses it.
- The fixture's suite cannot be started, or it gives no verdict while a copy of the result is left that darkmux
  cannot delete: the result still fails, and the record says why the grader could not be checked. A model's tests
  can cause both.

For the same reason, a copy that darkmux cannot make or start once the result's tests have run is a failed
`result` check, never a grader fault. So a full disk, or a sandbox or Docker that stops working in the middle of a
grading, is a fail too. When the record names one of these, repair it and grade the run again.

darkmux deletes the copies with `rm` and changes no permissions, so a folder that a test locked can stay in the
run's `grade-work` folder.

One case is left where a model's tests can get "could not be graded" for a wrong answer: a process they leave
behind that keeps the disk full, or slows the computer, until the fixture's suite itself ends without a
verdict. Grading the run again can then give the same answer, so read a run that repeatedly cannot be graded
before you run the eval again in its place.

A run also could not be graded, whatever its tests did, when the grading was interrupted, the eval's folder changed
during the run, the fixture's suite leaves no report at the start, a copy or the suite fails before the result's
tests have run, or a declared harmless edit turns out to change behavior.

A suite that hits its time limit is a fail with no extra run. No exit code has a meaning of its own, 75
included. A grader that fails must leave no report, or end red with no failing test named.

### Planted bugs and harmless edits

`verify.grade.behaviors.mutants` lists planted bugs. Each is applied to the fixture's own source in a copy,
and the run's tests must go red for every one. pepper-grinder has six, covering each behavior its baseline
leaves untested: pepper, row lock, boot guard and expiry parsing.

Edits that change no behavior must leave the tests green, so tests that read the source text instead of
running it do not count. The grader makes some itself: a blank line at the end of the file, and a space
added inside each planted bug's span.

Planted bugs are not graded at all when the suite is already red, or not portable, before one is planted.

The edited copies run in an order picked at random for each grading, planted bugs and harmless edits mixed
(#4066): a test that counts its runs cannot tell from a run's number what was edited. Only a copy with an added
space always runs after its bug, because it would show which code the bug is in. The report names them in the
workload's order. When an edit that changes no behavior turns the suite red, no planted bug can be graded, and
the copies that are not needed for the report are skipped.

A test can still read the source with its whitespace removed, so a workload may list its own edits that
keep behavior (`verify.grade.behaviors.harmless_edits`, workload schema 1.4, #3994), beside `mutants` and
in the same shape:

```json
"harmless_edits": [
  { "description": "adds an unused local", "file": "src/token.js", "find": "const raw = ", "replace": "const unused = 0; const raw = " }
]
```

- Each edit is applied to the fixture's own file in a copy and costs one more run of the suite.
- When the suite goes red on one, `behaviors` fails, saying the tests react to a harmless edit to the
  source.
- Before it fails the run, the grader runs the fixture's own suite with the same edit. When that suite's
  passing tests fail too, the edit is not harmless, and the grade is an error naming the workload, not a result about the
  model. That catches only what the fixture's own tests cover, so check each edit by hand.
- An edit whose `find` is not in the fixture's file exactly once is refused, as a planted bug's is.
- An edit or a planted bug whose `find` and `replace` are the same is refused before any model loads.

### Criteria

A workload may also name what it grades (`verify.grade.criteria`, #3386). Each criterion has:

- `id`: a slug;
- `name`;
- `description`: one line;
- `source`: a `path` to a file in the eval's repo and an `anchor`, text that occurs there exactly once;
- `tests` (optional): test names, as the suite's report names them.

A criterion is graded:

- by the planted bugs that name it (`"criterion": "<id>"` on a mutant): met when every one turns the suite
  red;
- by the tests it lists in `tests`: met when every one passes in the grader's run of the suite.

The grader records each one under `verify.grade.criteria` as met, missed or not graded
(`"not_graded": true`, with `passed` false). One that depends on planted bugs is not graded when the bugs
could not be, unless a test it names already failed.
One that names tests is not graded when the suite ends red but its report names no failing test (a throwing
`after` hook, for example): the report then cannot say which test failed.

`lab submit` shares the criteria (bundle format 6), and the evals site shows which a run missed, each linked
to its anchor at the eval's commit. A criterion that was not graded is sent as that (format 9), never as missed,
and `lab submit` says which.

A criteria list the grader cannot grade (an undeclared or ungraded criterion, an id used twice, an anchor not in
its file exactly once) is refused before any model loads, naming every problem, and again when a run is
graded.

Criteria are part of the workload, so adding them to an eval makes a new version of it. Runs shared before
stay as they were graded; run the eval again for results that carry the criteria.

The grader reads the eval's folder itself, so do not edit it while a run goes on. When the files the model was
given changed in the meantime (`node_modules` counts, the Finder's `.DS_Store` does not), the run is recorded as not graded, with the reason, and `lab submit` refuses it.
The kept run can still be graded from a checkout at its commit, as the next section shows.

## Grading a kept run again

`darkmux lab grade <run>...` grades kept runs again without re-running them, against the fixture content
each run started from: the checkout must hash to the run's `baseline_hash`. When it has moved on, pass a
checkout at the run's commit with `--fixture`. An eval passed that way brings its own workload and grader, so
the grade is by that commit's grader, not by the one registered now. `baseline_hash` leaves `node_modules` out,
but the scope check reads it: when the run started with one, the checkout needs the same one, or the difference
counts as the model's.

`--record` writes the result into the run's manifest. It is refused, before anything is graded, when the
grade could not be shown to be this run's:

- **The workload is not the one the run was made with** (its hash is not the run's
  `fixture.workload_sha256`). The grader is part of the workload, so a grade by a changed one is not this
  run's. When you fix a grader, that is a new version of the eval: commit it, raise its version and run it
  again. To record a grade by the run's own grader, check the eval out at the run's commit in a folder of its
  own and pass that folder with `--fixture`. An eval's author who wants the changed grader's verdict on record
  adds `--regrade "<why>"`: the manifest keeps the reason (`verify.grade.regraded_because`), and `lab submit`
  refuses the run until its own grader records a verdict again.
- **The run recorded no placement for its tests** (a run from before darkmux 5.11). No grade recorded now
  could be shown to have run where its tests did, so `lab submit` would refuse it.
- **The current `runtime.sandbox` and `runtime.tests_on_host` would grade somewhere else** than where the
  run's tests ran.
- **Under Docker, the image no longer has the runtime versions** the run measured in it.
- **The runtimes darkmux supplies for the workload are no longer the ones the run recorded.**

Every recorded grade carries `verify.grade.grader_sha256`, the SHA-256 of the eval document that graded.

A plain `lab grade` still grades such a run and shows the result, with one exception: when darkmux itself
would now run the suite on another build of a runtime than the run did, it refuses too. Regrade with the
darkmux that pins the run's build.

## What a run records

```
~/.darkmux/lab/<run-id>/
  sandbox/          the run's isolated copy-on-write clone, where the model works
  manifest.json     carries fixture.baseline_hash and final_hash (schema_version 6 and later)
  trajectory.jsonl  per-turn detail
```

The clone is near-instant where the filesystem supports it (`clonefile` on APFS, `--reflink` on btrfs, xfs
and zfs) and falls back to a deep copy everywhere else.

**Content hashes** are BLAKE3, formatted `blake3:<hex>`:

- `fixture.baseline_hash`: the source state before the run, captured at clone time, without the `eval_dir`.
  It proves two runs started from the same place.
- `final_hash`: the sandbox as it was kept, after the dispatch and the verify command, without the same
  built-in excludes as [the registry's hash](#the-fixture-manifest-fixturejson). Two runs with the same
  `final_hash` left bitwise-identical output. Do not compare it with `baseline_hash` to tell whether the
  model did anything: `verify.work_gate.sandbox_changed` says that.

**What the run read from the eval's folder.** `baseline_hash` leaves the `eval_dir` out, so
`fixture.eval_inputs` lists every other file the run read there, each with the hash of what was read: the
role's `.json` and `.md`, a `coding-task` workload's `promptFile` and its `sandboxSeed` folder. The workload
itself is `fixture.workload_sha256`. A run started by an older darkmux has no `eval_inputs`.

**The role.** Each dispatch's `dispatch.start` record carries a `role` block:

- the role's id;
- its `source`: `eval` for a schema 1.2 eval's `<eval_dir>/roles/`, `legacy_root` for an older eval's root
  `roles/`, `builtin` for darkmux's compiled-in role;
- the SHA-256 of the role's `.json`, its `.md` and the preamble (as the release ships it), next to the
  SHA-256 of the assembled prompt.

**What it ran with.** Written once, when the run ends, and read by `lab submit` instead of today's profile,
config or machine:

- `ran_with.models`: each model with the context window it was really served with, and where that came from;
- `ran_with.limits`: every limit with its value and where it was set (the `bounds` of `dispatch.start`), the
  sandbox's memory limit among them;
- `ran_with.request`: what the requests carried and the loop used: the reply cap, temperature, effort, timeout,
  both check-in intervals, the stall budget, and how a cut-off reply was handed back;
- `ran_with.compaction`, `ran_with.engine` (the engine, when darkmux manages it) and `ran_with.engine_args` (a
  server darkmux started itself);
- `ran_with.served` (a server darkmux started itself): the engine's version, the model's quantization, and the folder
  the server reads the model from with each file's name, size, inode and times. The folder is there only when its files
  are the ones listed before the server started and again once it answered. It holds a path, so the folder
  stays on this machine;
- `ran_with.system_sha256` and `ran_with.role`: hashes of the whole system prompt and of the role's files;
- `hardware`: chip, RAM, cores and the Mac's model, and no id of the machine;
- `killed_by`: what darkmux ended the run for, when it did.

**How it ended.** `lab submit` reads one classification of every ending:

| What ended the run | Shared? |
|---|---|
| The model stopped by itself | Yes, with its grade. |
| The model broke it: malformed, refused or empty tool calls, an unbroken loop, a reply with no end, the sandbox's memory limit with the model's commands counted in | Yes, as a fail, with the reason. |
| A limit the run was given: turns, total tokens, the cap of its one reply, number of compactions | Yes, with its grade and the reason. The work may have been done by then, so a pass stays a pass. |
| Anything else darkmux knows: an error from the model server, a server that went silent or closed the last reply with no finish reason and no end, or that broke off one of the replies the run was stopped for, a memory limit that darkmux's own runtime went over alone, a stop by you, a compaction that made no room | No. The refusal names the cause. |
| An ending this darkmux does not know | No. It is never guessed. |

A server that closes a reply with neither a finish reason nor the stream's end is still read as a finished reply,
so the loop behaves as before; the trajectory records it (`stream_fault`). When it happened before the last reply
the run went on, so it is shared with the count (`brokenReplies`). A server that sends a finish reason and never
`[DONE]` is not such a case.

Only Seatbelt says when the sandbox's memory limit ended a run. There darkmux stops the largest commands first, so a
command fails with exit code 137 and the run goes on; it ends the run only when that did not help, or when its own
runtime is over the limit alone, which is never counted against the model. Docker's limit is
the kernel's: it ends one command with exit code 137 and says nothing, and when it takes the whole container the run
has no reason darkmux knows, so it is refused. Landlock holds no memory limit.

**Telemetry.** The internal runtime and dispatch emit it as `category=telemetry` flow records on the flow
stream, with no flag and no sidecar file (#557). Sources include `lms`, `host`, `tokens`, `context`,
`compaction`, `detector`, `thermal` and `battery`.

**Derived numbers.** `darkmux run stats <run> --json` prints the full `RunStats` record.

## What `lab submit` proves

A result on the evals site names a commit of the eval. `lab submit` reads that commit from git, never from
the checkout as it is now, and refuses each run that did not start from it, naming the run and the reason:

- **The files the model was given.** The run's `baseline_hash` must be the hash of the commit's files. A run
  with no `baseline_hash` is refused.
- **The workload**, by `workload_sha256`, and the grade's criteria, which must be the ones it declares. The
  files are compared as git checks them out, so a checkout with Windows line ends is still the same eval.
- **The role and whatever else the run read from the eval's folder**, by `eval_inputs`. For a run from before
  `eval_inputs`, the role's hashes come from its `dispatch.start` record; a run with neither is refused.

A run that `darkmux lab loop` changed, by injecting a mission's context, by its own caps (`--max-turns`,
`--max-tokens`, `--timeout`) or by its own compaction or context window, is refused too: its manifest lists the
changes under `loop_changes`. Share a `lab run` instead.

Any uncommitted change refuses every run from that folder. Files that git ignores do not count as a change, but
they are not in the commit either, so what they do to a run depends on where they are:

| In the eval's folder | What happens |
|---|---|
| `.DS_Store`, written by the Finder, whether git ignores it or not | Accepted, and `lab submit` says so when the model could see it. |
| `node_modules`, and the other folders [the hash](#the-fixture-manifest-fixturejson) leaves out | Accepted, with a note: the hash does not cover them, so check that nothing in them was edited. |
| Anything else (a log, a build, a `.env`) | Refused, naming the files: the model could read them. Move them out and run again. |

`lab run` warns before the first model call when the eval's folder has uncommitted changes or such files, so
a batch is not spent on runs that cannot be shared.

The limits of this check:

- It reads what the run recorded on this machine, so it catches a mistake or an edit, not someone who forges a
  run's own records.
- File modes are not hashed.
- A limit on turns, tokens or time that was set through the environment or the config
  (`DARKMUX_RUNTIME_MAX_TURNS`, `runtime.max_turns`) is not refused. Format 10 sends each limit with its value
  and where it was set.
- An eval that uses git submodules cannot be shared: their files are not in its commit.
- A run regraded by another version of its grader before darkmux refused that shows only when the two versions
  declare different criteria. With the same criterion ids it cannot be told from the run's own grade.
- A tracked file inside a folder the hash leaves out (`lib/coverage/rules.txt`) is compared with the run's kept
  sandbox, so a run whose model changed that file is refused too. In a `sandboxSeed` folder such a file is not
  compared at all.
- On a disk that ignores case, a tracked top-level folder named like a run artifact in another case (`Target`,
  `Coverage`) is left out of the sandbox but not out of the commit's hash, so runs of that eval are refused.
  Name the folder something else.

## The submit bundle

`darkmux lab submit <run> --dry-run` writes the bundle and sends nothing. A bundle takes the oldest format
that carries what its runs recorded, so its `formatVersion` depends on them:

- **Format 6** carries [criteria](#criteria).
- **Format 7**: a run's hardware is `unknown`, and no run recorded where its work ran.
- **Format 8**: any run recorded where its work ran. Every run since darkmux 5.11 records its sandbox and
  tests; runtime versions are recorded since 5.14.

- **Format 9**: a criterion was not graded.
- **Format 10**: a run recorded [what it ran with](#what-each-run-ran-with-format-10), or was broken by the model
  or by a limit. Every run from a darkmux that records these is format 10, so a site that reads formats up to 9
  refuses it.

A run from before that still goes out in the format it always did, and a site that reads up to 9 takes it. Those
formats have no place for a mark, so `lab submit` tells you instead: that the machine is this one as of the submit,
that today's profile said which machine served the model, that the engine, its version, the quantization and the
weights are as of now, that a value is one you typed, or that more than one model answered.

Each run of a format 7 or later bundle also names the model the endpoint said answered (so an alias such as a
model family name resolves to the exact version) and the `reasoning_effort` the dispatch actually sent, or
null for either when there is none to name. Only a call to a role with no tools sends a
`reasoning_effort`; the sandboxed runtime never does.

The bundle never carries the endpoint's URL or host. A model name that reads as one (`studio.local/model`,
`host.example:8080`, `acme-mac:8080/model`, `user@host`, `localhost`, an IP address, a URL), or that holds a key
(`sk-`, `hf_`, `ghp_`, `AKIA` and the like, a JWT), is sent as null, and `lab submit` says so. A name such as `qwen3:14`,
`acme/sk-7b` or `org.name/model` is not one. An undotted `acme-mac:8080` cannot be told from a model's tag, so it is sent.
The patterns are `names_a_machine_or_key` in `crates/darkmux-lab/src/lab/submit/mod.rs`, and `model_names.json` beside it
lists names of both kinds.

### What each run ran with: format 10

Every run of a format 10 bundle carries each of these keys, null when the run did not record it.

| Key | Value |
|---|---|
| `ranWith` | What the manifest's `ran_with` holds: `models`, `limits` (each `{value, from}`, a null value meaning no limit, a 0 meaning 0), `compaction`, `sampling`, `engine`, `engineArgs`, `systemSha256`, `role`. Of `engineArgs` only flag names, numbers, booleans and a short list of known words are sent; the rest is `(withheld)`, and so is a number after a flag for a password, an account or an address. A value darkmux itself never writes is null; for `reasoningEffort`, where null means none was sent, it is `(withheld)`. |
| `ending` | `{ "reason", "causedBy" }`. `reason` is `stop` when the model stopped by itself; otherwise `causedBy` is `model`, and `passed` is false, or `limit`, and `passed` is the grader's verdict. |
| `graderSha256` | The SHA-256 of the eval document that graded. `lab submit` refuses a run that another document than its own graded, so it is always `workloadSha256`. |
| `servedModels` | Every model the replies named, null for one whose name is withheld. With more than one, `stack.servedModel` is null. |
| `stated` | The keys whose value the submitter typed: `machine`, `hardware`, `engine`, `engineBackend`, `engineVersion`, `quant`, `weightsHash`. |
| `network` | `model-endpoint` when the run's sandbox could reach no machine but the one it ran on and the model's endpoint, `open` when nothing held it to that. |
| `brokenReplies` | How many replies the server broke off before the last one: closed with no end, or gone silent. |
| `readAtSubmit` | What the run did not record and the submit read on this machine instead: `machine`, `engine`, `engineBackend`, `engineVersion`, `quant`, `weightsHash`, or nothing. A run on an engine darkmux manages records which one, so its `engine` is named there only for an older run. See [the engine, its version, the quantization and the weights](#the-engine-its-version-the-quantization-and-the-weights). |

The bundle itself carries `unshared`, null when it could not be counted: for each setup in the bundle, how many
more runs of the same setup and eval content this machine has that were not shared, as `passed`, `failed` and
`refused`, with `reportedBy: "submitter"`. Two runs are of one setup when their model, who served it (the engine,
its arguments, the provider or the endpoint), context window, reply cap, effort, machine and sandbox do not differ;
a value one of them did not record is no difference. Quantizations are not compared, since an LM Studio run records
none. A run that ended before darkmux
wrote a manifest is matched by its workload and profile names. `listed` holds each such run's key (the SHA-256
of its id) and outcome, at most 200, so the site can leave out the ones it has. A run's folder gets a
`shared.json` once a site took it; runs shared before darkmux wrote that file count as not shared.

### The engine, its version, the quantization and the weights

| The run | Where the facts come from |
|---|---|
| On LM Studio | LM Studio's listing, read at the submit: version, quantization and the folder to hash. A version installed after the run, and a folder changed after it, are null. |
| On Tensorfold or Flint | What the run recorded (`ran_with.served`). The weights hash is taken at the submit, from the recorded folder, when its files still have the recorded names, sizes, inodes and modification times; otherwise it is null. A file written over in place after the run, with the same size and its old modification time put back to the nanosecond, is not noticed. A server an older darkmux started gives only its version, until it is started again. |
| On Tensorfold or Flint, from a darkmux that recorded no engine | The engine and the model folder today's profile names, if no file in it is newer than the run. The version is null. With no such folder, the quantization and the weights are null. |
| On an endpoint the run names that today's profiles don't have, or that is not a managed engine now | Nothing but what you type. |
| On a `url` endpoint | Nothing but what you type: darkmux does not know its folder. |

Tensorfold's folder is the one its `serve` opens: the `main` revision in the Hugging Face cache (`HF_HUB_CACHE`,
`HF_HOME`), or the folder a profile names. The quantization is read from the model's `config.json` in LM Studio's
spelling (`4bit`, `MXFP4`), so one model on two engines compares; for one it does not name, LM Studio's word is taken
only if LM Studio lists that same folder. `--weights-dir` names a folder yourself; `--quant` needs `--engine` too. A
value you type that contradicts a recorded one is refused.

### Hardware

A run on an endpoint says which machine served it, so its numbers are read against the right hardware:

- A model LM Studio loaded on the submitting machine is that machine's.
- A host on darkmux's built-in provider registry (Anthropic, OpenAI, Azure OpenAI and Azure AI Foundry, the
  Gemini API, Google Vertex AI, Amazon Bedrock, OpenRouter, xAI) is the provider's: the run's hardware is
  `unknown` and its engine is the provider's name.
- Any other `url` endpoint declares `"hardware"` in `profiles.json`: `"submitting-machine"` or `"unknown"`.
  A run records the value when it starts.

`lab submit --hardware` corrects a run recorded before darkmux kept the value, or one that recorded the
wrong one. It never overrides an LM Studio model or a provider's host, it never turns a run recorded as
`unknown` into the submitting machine's, and it applies to every run of the submit. A run from before darkmux kept
the value is refused without it when its profile no longer lists the model: nothing then says which machine served it.

Every `dispatch`, `mission launch` and `lab run` refuses an endpoint whose host darkmux cannot read
unambiguously (a percent-encoded host, a backslash, whitespace, or a non-ASCII character other than IDNA's
full stops), and one that sets `hardware` where darkmux already knows it.

On macOS, a claim the run's own GPU reading disagrees with gets a note for you to check. The reading is the
whole machine's, so a hosted run that overlapped a local one can trip it. Your machine's chip, RAM and OS
are still sent, and the site decides what to show.

### Where each run's work ran: `isolation`

A run records the sandbox its work ran in, where its tests ran, and the exact version of every runtime it
recorded using. `submit` shares that with each run as `isolation`, so the site keeps a Seatbelt run apart
from a Docker one and a Node 22 run apart from a Node 24 one.

A version is never a workload's declaration. Under Seatbelt or Landlock it is darkmux's own pinned build;
under Docker it is what `node --version` (or `python3 --version`) printed in the run's image at `lab run`'s
preflight, before any model loads. A declared runtime the image does not have (a workload declaring Node 24
on an image with Node 22) refuses the run there, naming the declared and found versions and the image.

Every run of a format 8 bundle carries `isolation`, null for a run recorded before darkmux kept it. A bundle
of only such older runs keeps the format it had.

```json
"isolation": {
  "sandbox": "docker",
  "tests": "host",
  "image": "node:24-bookworm",
  "runtimes": [
    { "name": "node", "version": "24.22.3", "series": "24", "from": "darkmux", "used_by": ["tests"] },
    { "name": "node", "version": "24.11.0", "series": "24", "from": "image",   "used_by": ["model"] }
  ]
}
```

| Key | Value |
|---|---|
| `isolation` | The object below, or null when the run recorded none (a run from before darkmux 5.11, run manifest 1.4). |
| `sandbox` | `docker`, `seatbelt` or `landlock`: the `runtime.sandbox` the run's work ran in. Null when it ran in none (a one-call dispatch) or the setting was refused. |
| `tests` | `docker`, `seatbelt`, `landlock` or `host` (`runtime.tests_on_host`): where the run's tests and its grader's suite ran. Null for a run with no tests of its own. |
| `image` | Under Docker only: the image the work ran in, as the eval pins it (its digest included when it pins one), or `darkmux-runtime` when it pins none. Null for any other sandbox. |
| `runtimes` | A list, each entry one build of one runtime the run used, at most 8. See below for what is left out. |
| `runtimes[].name` | The runtime, such as `node` or `python`. |
| `runtimes[].version` | The exact version, always: darkmux's build, or what the image printed. |
| `runtimes[].series` | The line of releases the site keeps apart: Node's major (`24`), Python's major and minor (`3.13`). Null for a runtime darkmux knows no series for. |
| `runtimes[].from` | `darkmux` (darkmux's own pinned build) or `image` (measured in a Docker run's image). |
| `runtimes[].used_by` | Which part of the run it served: `["model"]` (the model's work in its sandbox), `["tests"]` (its tests and grader), or `["model", "tests"]`. |

**What `runtimes` leaves out.** A runtime the workload declares is recorded. Under Seatbelt or Landlock, so
is darkmux's default managed Node, which it picks from the project's own files with no declaration (#3861). Not
recorded: under Docker, the image's undeclared runtimes; the host's own tools. A run that got two builds of
an undeclared runtime (its model on Node 24, its tests on Node 22) names neither, and `submit` says so. So
an empty list means none was recorded (one of these, or an older run), never that none was used.

**`used_by` in two cases.** A run in which no test command and no grader suite started names no `tests` use.
Under Docker with `runtime.tests_on_host` a runtime appears twice: the image's for the model and darkmux's
for the tests.

### Grades that are not shared

A run whose grade cannot be shown to have run where its tests did is refused:

- one whose recorded grade ran elsewhere than its tests, and one whose grade an older darkmux's `--record`
  rewrote, losing where it ran. The refusal names the fix: grade it again with this darkmux where its tests
  ran;
- one with a recorded grade but no recorded placement. This has no fix; this darkmux's `--record` never
  writes one.

## `run stats` flags

`darkmux run stats` reports both detection gates, the streaming gate and the per-call checkpoint gate: they
judge different things and print separately.

In the set view (more than one run, or `--baseline`) each run's row ends with flags, short codes for a
failed check or a notable condition, defined in `stats_set::flags()`. The single-run view spells failed
checks out as sentences under "not reconciled, so do not quote these figures without saying so".

| Flag | Meaning |
|---|---|
| `OVERLAP` | Set view only: this run's window overlaps another run's in the same set. Host telemetry is matched by time window, so two overlapping runs would each claim the whole host's power. GPU-busy time and package energy are left out of the set's ranges and of cost per success for both, rather than apportioned. A run whose host figures are withheld (`ELSEWHERE` or `NO-HW`) counts as overlapping only when its records show model work on this machine (`compactor_calls_here` above 0, or unknown): otherwise its model's work draws nothing on this machine's meter. |
| `RUNTIME-ERROR`, `ESCALATED` | The runtime's own terminal result. A run can pass verify without doing the task (an untouched fixture can be green from the start), so this is flagged, never reclassified. |
| `INTERRUPTED` | A signal ended the run. The figures cover what completed before it, and the trajectory's terminal record says `interrupted`. |
| `VERDICT` | The runtime judged a checkpoint clean though its tail ratio is under the threshold: a sign the current threshold no longer matches the build that produced the run. A repeating verdict at a higher ratio is not one: the character check also decides, where words are too long for the ratio. Nor is a checkpoint under the `off` policy. |
| `UNBILLED` | A gate cut a stream before its usage frame arrived, so tokens per second covers only the billed subset. |
| `STREAMS` | A stream started but never ended. |
| `REST` | Rest exceeds wall: two counters measuring different windows. |
| `NO-TELEM` | No host telemetry landed in the run's window. |
| `TELEM-GAP` | Telemetry doesn't cover the whole run. Busy time and energy are withheld rather than extrapolated from a gap. |
| `NO-FLOW` | No flow records at all: the run's dispatch bounds are unknown. |
| `POLICY` | The detection policy the checkpoint records say ran differs from the one the host resolved. |
| `CHARS` | A turn's reasoning characters per token is outside the plausible band: one of the two counters may not measure what its name says. |
| `RATCHET` | The thermal ratchet doubled the rest delay mid-run. |
| `THROTTLE` | A busy sample recorded a CPU speed limit below 100%. |
| `ELSEWHERE` | Another machine served the run's model (`hardware: unknown`), so its host power, energy and thermal columns are empty: this machine's telemetry does not describe the machine that did the work. |
| `NO-HW` | The run recorded no hardware (`hardware: null`), so its host power, energy and thermal columns are empty: this machine's readings can't be attributed to it. |
| `UNGATED` | This run's `verify: pass` predates [the work gate](#the-work-gate) for its fixture: the old "verify command exited 0" signal, which a run that made zero edits also satisfies. It is flagged, never reinterpreted, so a series isn't silently compared across two definitions of success. |

**Host power for a run another machine served.** For a hosted seat or another Mac (`hardware: unknown` in
the record), host power, energy per token and thermal states are not this run's, so they print as not
measured; `--json` keeps this machine's own readings apart under `this_machine`. The same holds for a run
that recorded no hardware (`hardware: null`: a run from before darkmux recorded it, or one on an endpoint
that declares no `hardware`).

**Reading a comparison.** With `--baseline`, the "read before quoting" block names a mixed set of models, a
run whose pass came from a runtime error, a run listed in both arms (its ratio is 1.00x by construction, not
because nothing changed), and a withheld cost figure with the reason.
