#!/usr/bin/env python3
"""Choose what the nightly mutation sweep tests, and remember what it did.

    ci-mutants-nightly.py plan --state FILE --seed SHA --budget N --out DIR
    ci-mutants-nightly.py plan --files "PATH ..." --out DIR
    ci-mutants-nightly.py check --out DIR
    ci-mutants-nightly.py record --out DIR --shards DIR --current FILE --run ID --state-out FILE
    ci-mutants-nightly.py --self-test

The whole tree holds far more mutants than one night can test (#3710), so a
night takes a budget of them, in two halves:

  - what changed since the last sweep, oldest first. A file that does not fit,
    or whose shard did not finish, waits with the commit it was last swept at
    and is first in line the next night. After three failed nights it is named
    and left to the rotation;
  - the rotation: the next mutants after the last night's, in file and line
    order, over the whole tree. It takes whatever the first half leaves.

`plan` writes the choice as `pr.diff`, a diff that adds one line per chosen
mutant, so the PR-diff planner, shards and floor check run it unchanged.
`check` fails when that planner's own listing is missing a chosen mutant.
`record` writes the next state from what the shards really evaluated. A night
that evaluated less than half of its choice was an outage: nothing moves on.
"""
import argparse
import json
import os
import re
import subprocess
import sys
import tempfile
from collections import Counter
from pathlib import Path

MAX_TRIES = 3


def _at(mutant: dict) -> tuple[str, int]:
    return mutant["file"], mutant["span"]["start"]["line"]


def candidates(state: dict, changed: list[str]) -> list[dict]:
    """Every file with an unswept change, in line order, each with the commit to compare from."""
    waiting = {p["file"] for p in state["pending"]}
    new = [{"file": f, "base": state["swept_to"], "tries": 0} for f in sorted(changed) if f not in waiting]
    return state["pending"] + new


def take_changed(cands: list[dict], counts: dict[str, int], budget: int) -> tuple[list[dict], list[dict]]:
    """`(this night's, the ones that wait)`. The first in line always runs, so nothing waits forever."""
    taken, waiting, used = [], [], 0
    for c in cands:
        n = counts.get(c["file"], 0)
        if n == 0:
            continue
        if taken and used + n > budget:
            waiting.append(c)
        else:
            taken.append(c)
            used += n
    return taken, waiting


def rewind(after: dict | None, removed: int) -> dict | None:
    """`removed` deleted lines move the untested code up by at most as many, so go back that far."""
    return after and {"file": after["file"], "line": max(0, after["line"] - removed)}


def take_rotation(mutants: list[dict], after: dict | None, budget: int, taken: set[str]) -> tuple[list[dict], dict | None]:
    """The next `budget` mutants past `after`, and where they end: None at the end of the tree."""
    if budget <= 0:
        return [], after
    todo = sorted(mutants, key=_at)
    past = (after["file"], after["line"]) if after else ("", 0)
    todo = [m for m in todo if _at(m) > past] or todo
    chosen, end = [], None
    for m in todo:
        if len(chosen) >= budget and _at(m) != end:
            return chosen, {"file": end[0], "line": end[1]}
        end = _at(m)
        if m["name"] not in taken:
            chosen.append(m)
    return chosen, None


def chosen_diff(mutants: list[dict], read) -> str:
    """A diff that adds the first line of every chosen mutant: `--in-diff` keeps what it touches."""
    lines: dict[str, set[int]] = {}
    for file, line in map(_at, mutants):
        lines.setdefault(file, set()).add(line)
    out = []
    for file in sorted(lines):
        text = read(file).split("\n")
        out.append(f"diff --git a/{file} b/{file}\n--- a/{file}\n+++ b/{file}\n")
        added = 0
        for start, count in _runs(sorted(lines[file])):
            out.append(f"@@ -{start - 1 - added},0 +{start},{count} @@\n")
            out += [f"+{line}\n" for line in text[start - 1:start - 1 + count]]
            added += count
    return "".join(out)


def _runs(numbers: list[int]) -> list[tuple[int, int]]:
    runs: list[tuple[int, int]] = []
    for n in numbers:
        if runs and n == sum(runs[-1]):
            runs[-1] = (runs[-1][0], runs[-1][1] + 1)
        else:
            runs.append((n, 1))
    return runs


def next_state(night: dict, evaluated: set[str], not_built: set[str], run: str) -> tuple[dict, list[str]]:
    """`(state for the next night, what a reader must know)`."""
    spin = night["rotation"]
    done = evaluated | not_built
    everything = {n for c in night["changed"] for n in c["names"]} | set(spin["names"])
    outage = len(everything & done) * 2 < len(everything)
    pending, notes = list(night["waiting"]), []
    if outage:
        notes.append(f"Only {len(everything & done)} of {len(everything)} chosen mutants were tested: an outage, so "
                     "no try is counted and the rotation stays where it was.")
    for c in night["changed"]:
        left = len(set(c["names"]) - done)
        tries = c["tries"] + (not outage)
        if left and tries >= MAX_TRIES:
            notes.append(f"`{c['file']}` did not finish in {tries} nights ({left} untested): left to the rotation.")
        elif left:
            pending.append({"file": c["file"], "base": c["base"], "tries": tries})
    missed = Counter(n.split(":")[0] for n in set(spin["names"]) - done)
    if missed and not outage:
        notes.append("The rotation moved on without testing: "
                     + ", ".join(f"`{f}` ({n})" for f, n in sorted(missed.items())) + ". Next chance: the next cycle.")
    return {"swept_to": night["swept_to"], "pending": pending,
            "rotation": spin["start"] if outage else spin["end"], "run": run}, notes


def _git(root: Path, *args: str) -> str:
    return subprocess.run(["git", *args], cwd=root, capture_output=True, text=True, check=True).stdout


def _removed_since(root: Path, base: str, after: dict | None) -> int:
    if after is None:
        return 0
    stat = _git(root, "diff", "--numstat", "--no-renames", base, "HEAD", "--", after["file"]).split()
    return int(stat[1]) if stat else 0


def plan(root: Path, out: Path, state: dict, budget: int, list_mutants) -> dict:
    """Choose the night and write `pr.diff` and `night.json`. `list_mutants(diff or None)` lists mutants."""
    changed = _git(root, "diff", "--name-only", "--no-renames", "--diff-filter=d", state["swept_to"], "HEAD",
                   "--", "*.rs").splitlines()
    cands = candidates(state, changed)
    since = "".join(_git(root, "diff", "--no-color", "--no-ext-diff", "--no-renames", c["base"], "HEAD", "--", c["file"])
                    for c in cands)
    in_diff = list_mutants(since) if since else []
    now, waiting = take_changed(cands, Counter(m["file"] for m in in_diff), budget // 2)
    by_file = {c["file"]: [m for m in in_diff if m["file"] == c["file"]] for c in now}
    chosen = [m for ms in by_file.values() for m in ms]

    every = list_mutants(None)
    start = rewind(state["rotation"], _removed_since(root, state["swept_to"], state["rotation"]))
    spin, end = take_rotation(every, start, budget - len(chosen), {m["name"] for m in chosen})
    night = {
        "swept_to": _git(root, "rev-parse", "HEAD").strip(),
        "changed": [{**c, "names": [m["name"] for m in by_file[c["file"]]]} for c in now],
        "waiting": waiting,
        "rotation": {"start": start, "end": end, "names": [m["name"] for m in spin]},
        "tree": len(every),
    }
    _write_choice(root, out, night, chosen + spin)
    return night


def _write_choice(root: Path, out: Path, night: dict, chosen: list[dict]) -> None:
    (out / "pr.diff").write_text(chosen_diff(chosen, lambda f: (root / f).read_text()))
    (out / "night.json").write_text(json.dumps(night, indent=1) + "\n")


def named_files(root: Path, out: Path, files: list[str], list_mutants) -> dict:
    """A dispatch that names files tests all of them, and touches no state."""
    chosen = [m for m in list_mutants(None) if m["file"] in files]
    none = sorted(set(files) - {m["file"] for m in chosen})
    if none:
        sys.exit(f"no mutant in: {' '.join(none)}")
    night = {"named": files, "names": [m["name"] for m in chosen]}
    _write_choice(root, out, night, chosen)
    return night


def chosen_names(night: dict) -> set[str]:
    if "named" in night:
        return set(night["names"])
    return {n for c in night["changed"] for n in c["names"]} | set(night["rotation"]["names"])


def unlisted(night: dict, listing: list[dict]) -> set[str]:
    """Chosen mutants the planner would not run."""
    return chosen_names(night) - {m["name"] for m in listing}


def describe(night: dict) -> str:
    """The plan's section of the run summary."""
    if "named" in night:
        return f"## Mutation sweep: {len(night['names'])} mutants in the files this dispatch named\n"
    spin, waiting = night["rotation"], night["waiting"]
    place = lambda at: f"`{at['file']}:{at['line']}`" if at else "the end of the tree"
    begin = place(spin["start"]) if spin["start"] else "the start of the tree"
    return "\n".join([
        "## Mutation sweep: what this night tests",
        "",
        f"- changed since it was last swept: {sum(len(c['names']) for c in night['changed'])} mutants in "
        f"{len(night['changed'])} file(s)" + (f"; {len(waiting)} file(s) wait for the next night" if waiting else ""),
        f"- rotation: {len(spin['names'])} of the tree's {night['tree']} mutants, from {begin} to {place(spin['end'])}",
        "",
    ])


def excluded_names(patterns: str) -> set[str]:
    """The mutant names behind the plan's anchored, escaped `--exclude-re` lines."""
    return {re.sub(r"\\(.)", r"\1", p[1:-1]) for p in patterns.splitlines() if p}


def evaluated_names(shards: Path) -> set[str]:
    names = set()
    for f in shards.glob("**/outcomes.json"):
        scenarios = [o["scenario"] for o in json.loads(f.read_text())["outcomes"]]
        names |= {s["Mutant"]["name"] for s in scenarios if isinstance(s, dict)}
    return names


def may_record(planned_from: dict | None, current: dict | None, run: str) -> bool:
    """Only over the state this night was planned from, or over this run's own earlier attempt."""
    return current == planned_from or (current or {}).get("run") == run


def _cargo_mutants(root: Path, out: Path):
    def listing(diff: str | None) -> list[dict]:
        args = ["cargo", "mutants", "--workspace", "--list", "--json"]
        if diff is not None:
            (out / "since.diff").write_text(diff)
            args += ["--in-diff", str(out / "since.diff")]
        text = subprocess.run(args, cwd=root, stdout=subprocess.PIPE, text=True, check=True).stdout
        return json.loads(text) if text.strip() else []
    return listing


def _read_state(path: str | None) -> dict | None:
    return json.loads(Path(path).read_text()) if path and Path(path).exists() else None


def main() -> int:
    p = argparse.ArgumentParser()
    p.add_argument("verb", choices=["plan", "check", "record"])
    for flag in ("--state", "--seed", "--files", "--shards", "--current", "--run", "--state-out"):
        p.add_argument(flag)
    p.add_argument("--budget", type=int)
    p.add_argument("--out", type=Path, required=True)
    a = p.parse_args()
    root = Path.cwd()

    if a.verb == "plan":
        a.out.mkdir(exist_ok=True)
        lister = _cargo_mutants(root, a.out)
        if a.files:
            night = named_files(root, a.out, a.files.split(), lister)
        else:
            state = _read_state(a.state)
            night = plan(root, a.out, state or {"swept_to": a.seed, "pending": [], "rotation": None}, a.budget, lister)
            (a.out / "state-in.json").write_text(json.dumps(state))
        print(describe(night))
        return 0

    night = json.loads((a.out / "night.json").read_text())
    if a.verb == "check":
        lost = unlisted(night, json.loads((a.out / "mutants.json").read_text()))
        if lost:
            print(f"::error::the planner's listing lacks {len(lost)} chosen mutant(s), such as {min(lost)}")
        return 1 if lost else 0

    if not may_record(_read_state(str(a.out / "state-in.json")), _read_state(a.current), a.run):
        print("Another sweep recorded its state since this one was planned, so this one records nothing.")
        return 0
    not_built = excluded_names((a.out / "exclude-re.txt").read_text())
    state, notes = next_state(night, evaluated_names(Path(a.shards)), not_built, a.run)
    Path(a.state_out).write_text(json.dumps(state, indent=1) + "\n")
    print("\n".join(["## Mutation sweep: what the next night starts from", "", *(f"- {n}" for n in notes),
                     f"- swept up to `{state['swept_to'][:9]}`, {len(state['pending'])} file(s) waiting", ""]))
    return 0


# ---------------------------------------------------------------------------
# Self-test
# ---------------------------------------------------------------------------

def _mutant(file: str, line: int, tag: str = "x", end: int | None = None) -> dict:
    return {"name": f"{file}:{line}:1: {tag}", "file": file,
            "span": {"start": {"line": line, "column": 1}, "end": {"line": end or line, "column": 2}}}


def _names(mutants: list[dict]) -> list[str]:
    return [m["name"].split(": ")[0].removesuffix(":1") + m["name"].split(": ")[1].strip("x") for m in mutants]


def _cand(file: str, base: str = "B", tries: int = 0) -> dict:
    return {"file": file, "base": base, "tries": tries}


def _night(**kw) -> dict:
    return {"swept_to": "NEW", "waiting": [], "changed": [], "rotation": {"start": None, "end": None, "names": []}, **kw}


def _unit_cases(eq) -> None:
    state = {"swept_to": "S", "pending": [_cand("z.rs", "OLD", 1)], "rotation": None}
    eq(candidates(state, ["a.rs", "z.rs"]), [_cand("z.rs", "OLD", 1), _cand("a.rs", "S")],
       "a waiting file is first in line and keeps the commit it was last swept at")

    cands = [_cand("big.rs"), _cand("none.rs"), _cand("small.rs"), _cand("mid.rs")]
    counts = {"big.rs": 7, "small.rs": 2, "mid.rs": 9}
    eq(take_changed(cands, counts, 10), ([cands[0], cands[2]], [cands[3]]),
       "files fill the budget in order; one with no mutants is done; one that does not fit waits")
    eq(take_changed(cands[:1], counts, 3), (cands[:1], []), "a file larger than the budget still runs when it is first")
    eq(take_changed(cands[2:], counts, 5), ([cands[2]], [cands[3]]), "a file larger than the budget waits when it is not first")

    tree = [_mutant("b.rs", 5), _mutant("a.rs", 9), _mutant("a.rs", 2), _mutant("a.rs", 9, "y"), _mutant("b.rs", 1)]
    got, end = take_rotation(tree, None, 2, set())
    eq((_names(got), end), (["a.rs:2", "a.rs:9", "a.rs:9y"], {"file": "a.rs", "line": 9}),
       "the rotation goes by file and line, and never stops inside a line")
    got, end = take_rotation(tree, end, 2, set())
    eq((_names(got), end), (["b.rs:1", "b.rs:5"], None), "the end of the tree starts the next cycle")
    got, end = take_rotation(tree, None, 1, {"a.rs:2:1: x"})
    eq((_names(got), end), (["a.rs:9", "a.rs:9y"], {"file": "a.rs", "line": 9}),
       "a mutant the changed half took is passed over and costs nothing")
    eq(take_rotation(tree, {"file": "a.rs", "line": 2}, 0, set()), ([], {"file": "a.rs", "line": 2}),
       "with no budget left the rotation stays where it is")
    eq(take_rotation([], None, 5, set()), ([], None), "an empty tree has no rotation")

    eq([rewind(None, 3), rewind({"file": "a.rs", "line": 9}, 4), rewind({"file": "a.rs", "line": 2}, 4)],
       [None, {"file": "a.rs", "line": 5}, {"file": "a.rs", "line": 0}], "deleted lines move the rotation back")

    text = {"a.rs": "l1\nl2\nl3\nl4\n", "b.rs": "m1\n"}
    want = ("diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -0,0 +1,2 @@\n+l1\n+l2\n@@ -1,0 +4,1 @@\n+l4\n"
            "diff --git a/b.rs b/b.rs\n--- a/b.rs\n+++ b/b.rs\n@@ -0,0 +1,1 @@\n+m1\n")
    chosen = [_mutant("b.rs", 1), _mutant("a.rs", 4), _mutant("a.rs", 1), _mutant("a.rs", 2), _mutant("a.rs", 2, "y")]
    eq(chosen_diff(chosen, text.get), want, "one section per file, its lines in order, each line once")

    a, b, w = {**_cand("a.rs"), "names": ["a1", "a2"]}, {**_cand("b.rs", tries=2), "names": ["b1"]}, _cand("w.rs")
    spin = {"start": {"file": "r.rs", "line": 1}, "end": {"file": "r.rs", "line": 8}, "names": ["r1", "r2", "r3"]}
    night = _night(changed=[a, b], waiting=[w], rotation=spin)
    st, notes = next_state(night, {"a1", "a2", "b1", "r1", "r2", "r3"}, set(), "7")
    eq((st, notes), ({"swept_to": "NEW", "pending": [w], "rotation": spin["end"], "run": "7"}, []), "a finished night moves on")
    st, _ = next_state(night, {"a1", "b1", "r1", "r2", "r3"}, {"a2"}, "7")
    eq(st["pending"], [w], "a mutant this platform does not build is not waited for")
    st, notes = next_state(night, {"a1", "b1", "r1", "r2"}, set(), "7")
    eq((st["pending"], st["rotation"]), ([w, _cand("a.rs", tries=1)], spin["end"]),
       "a file with one untested mutant waits, behind the ones already waiting")
    eq(any("r.rs" in n or "r3" in n for n in notes), True, "what the rotation left untested is named")
    st, notes = next_state(night, {"a1", "a2", "r1", "r2", "r3"}, set(), "7")
    eq((st["pending"], any("b.rs" in n for n in notes)), ([w], True), "the third failed night names the file and gives up")
    st, notes = next_state(night, {"a1", "r1"}, set(), "7")
    eq((st["pending"], st["rotation"], bool(notes)), ([w, _cand("a.rs"), _cand("b.rs", tries=2)], spin["start"], True),
       "a night that tested under half is an outage: no try is counted and the rotation stays")
    st, _ = next_state(night, {"a1", "a2", "r1"}, set(), "7")
    eq(st["rotation"], spin["end"], "exactly half is not an outage")


    a_name = "a-b/c.rs:9:1: replace f -> Vec<u8> with vec![] & (x|y) #1 ~ ^$"
    summary = _summary_script()
    eq(excluded_names(f"^{summary.rust_regex_escape(a_name)}$\n"), {a_name}, "an exclusion reads back as its mutant's name")
    old, new = {"run": "6"}, {"run": "7"}
    eq([may_record(old, old, "7"), may_record(None, None, "7"), may_record(old, new, "7"), may_record(old, new, "8"),
        may_record(None, new, "8")], [True, True, True, False, False],
       "a night records over the state it was planned from or its own earlier attempt, never over another's")
    eq(chosen_names(night), {"a1", "a2", "b1", "r1", "r2", "r3"}, "both halves are chosen")
    eq(unlisted(night, [{"name": n} for n in ("a1", "a2", "b1", "r1", "r3", "extra")]), {"r2"},
       "a chosen mutant the planner does not list is a fault, an extra one is not")
    eq(chosen_names({"named": ["a.rs"], "names": ["a1"]}), {"a1"}, "a dispatch that names files chooses their mutants")
    with tempfile.TemporaryDirectory() as tmp:
        shard = Path(tmp) / "mutants-in-diff-shard-0/mutants-out/mutants.out"
        shard.mkdir(parents=True)
        (shard / "outcomes.json").write_text(json.dumps(
            {"outcomes": [{"scenario": "Baseline"}, {"scenario": {"Mutant": {"name": "a1"}}}]}))
        eq(evaluated_names(Path(tmp)), {"a1"}, "a shard's outcomes name what it tested, the baseline aside")


def _summary_script():
    import importlib.util
    spec = importlib.util.spec_from_file_location("summary", Path(__file__).with_name("ci-mutants-summary.py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class _World:
    """A real git repository whose mutants are its lines holding `M`, and a tester with a clock."""

    # Throwaway local repositories: nothing from the git setup of the machine the test runs on.
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env |= {"GIT_CONFIG_GLOBAL": "/dev/null", "GIT_CONFIG_SYSTEM": "/dev/null"}

    def __init__(self, root: Path):
        self.root = root
        self.git("init", "-q")
        self.files: dict[str, list[str]] = {}

    def git(self, *args: str) -> str:
        cmd = ["git", "-c", "user.name=t", "-c", "user.email=t@example.com", *args]
        return subprocess.run(cmd, cwd=self.root, env=self.env, capture_output=True, text=True, check=True).stdout

    def commit(self) -> str:
        for f in self.git("ls-files").split():
            (self.root / f).unlink()
        for f, lines in self.files.items():
            (self.root / f).write_text("".join(line + "\n" for line in lines))
        self.git("add", "-A")
        self.git("commit", "-q", "--allow-empty", "-m", "c")
        return self.git("rev-parse", "HEAD").strip()

    def list_mutants(self, diff: str | None) -> list[dict]:
        every = [_mutant(f, i + 1, t) for f, lines in self.files.items() if f.endswith(".rs")
                 for i, t in enumerate(lines) if "M" in t]
        if diff is None:
            return every
        touched, file, line = set(), "", 0
        for raw in diff.splitlines():
            if raw.startswith("+++ b/"):
                file = raw[6:]
            elif m := re.match(r"@@ -\S+ \+(\d+)", raw):
                line = int(m[1])
            elif raw.startswith("+") or raw.startswith(" "):
                assert self.files[file][line - 1] == raw[1:], f"{file}:{line} does not match the tree"
                if raw.startswith("+"):
                    touched.add((file, line))
                line += 1
        return [m for m in every if (m["file"], m["span"]["start"]["line"]) in touched]


def _plan_cases(eq) -> None:
    with tempfile.TemporaryDirectory() as tmp:
        root, out = Path(tmp) / "repo", Path(tmp) / "plan"
        root.mkdir()
        out.mkdir()
        world = _World(root)
        body = {f: [f"M{f}{i}" for i in range(10)] for f in ("a.rs", "b.rs")}
        world.files = {**body, "w.rs": ["old"]}
        first = world.commit()
        world.files["w.rs"] = ["Mw"]
        second = world.commit()
        world.files["a.rs"] = body["a.rs"][3:]
        for f in ("c.rs", "d.rs"):
            world.files[f] = [f"M{f}{i}" for i in range(6)]
        head = world.commit()
        state = {"swept_to": second, "pending": [_cand("w.rs", first, 1)], "rotation": {"file": "a.rs", "line": 5}}
        night = plan(root, out, state, 14, world.list_mutants)
        got = {c["file"]: len(c["names"]) for c in night["changed"]}
        eq((got.get("w.rs"), night["swept_to"]), (1, head),
           "a waiting file is compared from its own commit, though nothing changed since the last night")
        eq(("d.rs" in got, [c["file"] for c in night["waiting"]]), (False, ["d.rs"]), "changes take at most half the night")
        eq(night["rotation"]["start"], {"file": "a.rs", "line": 2}, "three lines deleted above the rotation move it back three")
        eq(len(chosen_names(night)) >= 14, True, "the rotation takes what the changes leave")

        past_the_end = {"swept_to": head, "pending": [], "rotation": {"file": "z.rs", "line": 1}}
        night = plan(root, out, past_the_end, 4, world.list_mutants)
        eq([n.split(": ")[1] for n in night["rotation"]["names"]], body["a.rs"][3:7],
           "a rotation left past a deleted last file starts over")


def _state_branch(eq) -> None:
    """The branch round trip, against a real bare repository."""
    script = Path(__file__).with_name("ci-mutants-sweep-state.sh").resolve()
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp) / "repo"
        root.mkdir()
        world = _World(root)
        world.files = {"a.rs": ["M"]}
        world.commit()
        subprocess.run(["git", "init", "-q", "--bare", f"{tmp}/origin"], check=True)
        world.git("remote", "add", "origin", f"{tmp}/origin")
        file = Path(tmp) / "state.json"

        def call(verb: str) -> int:
            return subprocess.run([str(script), verb, str(file)], cwd=root, env=world.env, capture_output=True).returncode

        eq((call("read"), file.exists()), (0, False), "no branch yet is a fresh start, not a failure")
        for text in ('{"run": "1"}', '{"run": "2"}'):
            file.write_text(text)
            wrote = call("write")
            file.unlink()
            eq((wrote, call("read"), file.read_text()), (0, 0, text), "what is written is what the next night reads")
        eq(world.git("ls-remote", "origin").split()[1:], ["refs/heads/mutation-sweep"], "only its own branch is pushed")
        eq(world.git("rev-list", "--count", "FETCH_HEAD").strip(), "2", "each night adds a commit")
        file.unlink()
        world.git("remote", "set-url", "origin", f"{tmp}/gone")
        eq((call("read") != 0, file.exists()), (True, False), "an unreachable origin is a failure, never a fresh start")


def _simulate(eq) -> None:
    """Edits, moved lines, a deleted file, lost shards and one dead night, then quiet ones."""
    import random
    rng = random.Random(3710)
    with tempfile.TemporaryDirectory() as tmp:
        root, out = Path(tmp) / "repo", Path(tmp) / "plan"
        root.mkdir()
        out.mkdir()
        world = _World(root)
        serial = 0

        def fresh() -> str:
            nonlocal serial
            serial += 1
            return f"M{serial}"

        world.files = {f"{c}.rs": [fresh() for _ in range(30)] for c in "abcdef"} | {"n.md": ["M"]}
        state = {"swept_to": world.commit(), "pending": [], "rotation": None}
        born, tested = {}, {}
        sizes = []
        for night in range(60):
            if night < 25:
                for f in rng.sample(sorted(f for f in world.files if f.endswith(".rs")), 2):
                    at = rng.randrange(len(world.files[f]) or 1)
                    world.files[f][at:at + rng.randrange(9)] = [fresh() for _ in range(rng.randrange(9))]
                if night == 10:
                    del world.files["c.rs"]
                world.commit()
            for t in (t for f, ls in world.files.items() if f.endswith(".rs") for t in ls):
                born.setdefault(t, night)
            chosen = plan(root, out, state, 24, world.list_mutants)
            names = [n for c in chosen["changed"] for n in c["names"]] + chosen["rotation"]["names"]
            listed = {m["name"] for m in world.list_mutants((out / "pr.diff").read_text())}
            eq(sorted(set(names) - listed), [], f"night {night}: the planner lists every chosen mutant")
            sizes.append(len(listed))
            lost = set() if night >= 25 else set(rng.sample(sorted(names), len(names) if night == 5 else len(names) // 6))
            for n in set(names) - lost:
                tested[n.split(": ")[1]] = night
            state, _ = next_state(chosen, set(names) - lost, set(), str(night))
        alive = {t for f, ls in world.files.items() if f.endswith(".rs") for t in ls}
        eq(sorted(t for t in alive if tested.get(t, -1) < born[t]), [], "every line alive at the end was tested as it is now")
        eq(sorted(t for t in alive if tested.get(t, -1) < 40), [], "twenty quiet nights test the whole tree again")
        eq(max(sizes) <= 40, True, f"no night grows past its budget by more than one file's edits: {max(sizes)}")
        eq(state["pending"], [], "nothing is left waiting")


def self_test() -> int:
    failures: list[str] = []

    def eq(got, want, why):
        if got != want:
            failures.append(f"  {why}\n    want {want!r}\n    got  {got!r}")

    for group in (_unit_cases, _plan_cases, _state_branch, _simulate):
        try:
            group(eq)
        except NotImplementedError:
            failures.append(f"  {group.__name__}: not written yet")
    if failures:
        print(f"nightly sweep self-test FAILED ({len(failures)}):\n" + "\n".join(failures[:12]))
        return 1
    print("nightly sweep self-test passed")
    return 0


if __name__ == "__main__":
    sys.exit(self_test() if "--self-test" in sys.argv else main())
