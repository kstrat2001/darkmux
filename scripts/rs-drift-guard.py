#!/usr/bin/env python3
# rs-drift-guard.py (#1469) — the .rs string-literal half of the retired-terms
# drift guard.
#
# The docs-drift guard in .github/workflows/ci.yml catches `darkmux <retired-verb>`
# spellings in DOCS. It anchors on `darkmux <verb>` and scans doc surfaces only, so
# it structurally MISSES a retired verb baked into a Rust user-facing string —
# help text, an error/hint message, a `println!`/`format!` banner. That blind spot
# recurred ~5 times across the 2.0 arc (e.g. #1468 shipped a stale
# `mission ship --merge` banner). This script closes it: it scans `.rs` files for
# the curated retired-verb list appearing INSIDE string literals.
#
# Match discipline (mirrors the docs guard's "anchor, don't flag incidental words"):
#   * the verbs the docs guard also bans (`RETIRED_VERBS`) are matched ONLY in the
#     `darkmux <verb>` invocation form — never bare, so the English words "swap" /
#     "ship" / "phase" never trip it. ci.yml reads that one list through
#     `--docs-pattern`, so the two halves cannot drift apart (#3804);
#   * genuinely command-shaped multi-word forms (`mission ship`, `crew sync`,
#     `ship --merge`, ...) are matched anywhere inside a string literal, since they
#     read as a command a user would be told to run.
# Every string literal counts (a `\\` continuation and a raw string span lines), and
# so does a doc comment, which clap prints as `--help` text. Plain `//` comments are
# skipped (a comment explaining a retirement is legitimate).
#
# False positives (a test asserting the retirement, a noun use like the
# "darkmux skills freshness" doctor-check name) are allowlisted with an inline
# marker on the offending line OR the line immediately above it (or, for a hit
# inside a literal that spans lines, on or above the line the literal starts on):
#   // drift-guard:allow <verb> — <reason>
#
# Dependency-light: Python 3 stdlib only. Run locally with `python3 scripts/rs-drift-guard.py`;
# `--self-test` proves each form is read.

import os
import re
import sys

# ---- The retired-verb list — ONE place the guard reads (#1469) ----
# Command-shaped multi-word forms: matched anywhere inside a string literal
# because the whole phrase reads as a command. Retired across the 2.0 arc
# (#1405/#1426/#1463/#1465 and the review restructure).
RETIRED_COMMAND_PHRASES = [
    "crew sync",         # openclaw shell-out reconcile — removed (#1405)
    "crew dispatch",     # -> `darkmux dispatch <role>` (#1426)
    "mission run",       # -> `mission launch coder-phase` (#1426 ship-4)
    "mission ship",      # retired; the frontier does git/gh, then `mission finalize` (#1463)
    "ship --merge",      # the stale-banner shape #1468 shipped
    "optimize scaffold", # retired optimize/scaffold verb
    "doctor --fix",      # doctor is read-only; no --fix
    "lab review-bench",  # -> `lab eval <role>` (#1465)
    "pr-review run",     # -> `mission launch review` (#1426)
    "mission propose",   # removed in 4.0; write the config by hand, then `mission launch` (#2912)
    "notebook draft",    # removed in 4.0; the darkmux-lab-notebook skill (#2913)
    "notebook list",     # removed in 4.0; the darkmux-lab-notebook skill (#2913)
    "mission add-phase",      # removed in 4.0; phases come from the mission config (#2954)
    "darkmux mission start",  # removed in 4.0; `mission launch` starts the mission it creates (#2954)
    "mission pause",          # removed in 4.0; `mission finalize` / `mission abort` end a run (#2954)
    "mission resume",         # removed in 4.0 with `mission pause` (#2954)
    "dispatch --phase-id",    # removed in 4.0; a dispatch no longer names a phase (#2954)
    "lab run list",      # -> `run list --kind lab` (4.0, one run noun)
    "lab run inspect",   # -> `run inspect` (4.0, one run noun)
    "lab run stats",     # -> `run stats` (4.0, one run noun)
    "lab run compare",   # -> `run compare` (4.0, one run noun)
    "dispatch --session-id",      # -> `dispatch --name` (4.0, session is internal)
    "flow note --session-id",     # -> `flow note --execution` (4.0)
    "flow catch --session-id",    # -> `flow catch --execution` (4.0)
    "flow record --session-id",   # -> `flow record --execution` (4.0)
    "tier-decision --session-id", # -> `tier-decision --execution` (4.0)
    "flow tail --session",        # -> `flow tail --execution` (4.0)
    "correction list --session",  # -> `memory correction list --execution` (4.0)
    "lab eval",                   # removed in 5.0; `lab run <workload>` / `mission launch review` (#3036)
    "lab run --runs",             # -> `lab run --repeat` (4.0)
    "lab tune --runs",            # -> `lab tune --repeat` (4.0)
    "mission status --missions",  # -> `mission status --named` (4.0)
    "dm lab",                     # never a command: the program is `darkmux` (#3809)
]

# Retired phrases with an unrelated same-spelled use, as raw regexes. The
# `mission dispatch` verb is gone (#2954: `dispatch <role> --profile
# <p>@<machine>`), but `mission dispatch terminated before completion` is the
# launcher's own error text and stays legal.
RETIRED_COMMAND_REGEXES = [
    r"\bmission dispatch\b(?! terminated)",
]

# The verbs matched ONLY in the `darkmux <verb>` form, in .rs text, in the shipped
# artifacts and in the docs (ci.yml takes them through `--docs-pattern`), so common
# English words never trip. (`pr-review\b` deliberately excludes the live
# `pr-reviewer` role id — no word boundary after `pr-review` inside `pr-reviewer`.)
RETIRED_VERBS = [
    "profiles",        # -> `profile list`
    "scan",            # -> `profile scan`
    "notebook",        # the darkmux-lab-notebook skill
    "external",
    "status",          # -> `machine status` (#1426 phase 3)
    "model",           # -> `machine {status,resources,eject}` (#1426 phase 3)
    "lessons",         # -> `memory lesson`
    "swap",            # residency is internal to gestalt now (#1426 phase 3)
    "crew",            # the crew family dissolved entirely (#1426 ship-2)
    "fleet",           # -> `machine {list,add,remove}` (#1426)
    "recommendations", # retired
    "skills",          # -> `darkmux init` (#1426 phase 2)
    "phase",           # the phase family retired entirely (#1463)
    "sprint",          # ephemeral sprint vocab retired
    "pr-review",       # -> `mission launch review` (#1426)
    "mission run", "mission ship",
    "mission close",   # -> `mission finalize` (#1463)
    "mission propose", "mission dispatch", "mission add-phase", "mission start", "mission pause", "mission resume",
    "lab runs", "lab inspect", "lab compare",    # -> `run list|inspect|compare`
    "lab workloads",                             # -> `lab workload list`
    "lab fixtures", "lab register", "lab unregister",  # -> `lab fixture list|register|unregister`
    "lab review-bench", "lab eval", "lab notebook",
    "lab run list", "lab run inspect", "lab run stats", "lab run compare",
]

ALLOW_MARKER = "drift-guard:allow"

ROOTS = ["src", "runtime/src"]  # plus crates/*/src, discovered below

# (#2497) The shipped non-.rs artifacts a user or a local model reads: role
# prompts, mission configs, workloads, skills and the example registry. Scanned
# as PROSE (every line, no string-literal step). Lab fixtures are excluded: they
# hold historical diffs under review that are supposed to name old verbs.
ARTIFACT_ROOTS = ["templates/builtin"]
ARTIFACT_FILES = ["profiles.example.json"]
ARTIFACT_EXCLUDE = ["templates/builtin/lab-fixtures"]
ARTIFACT_EXTS = (".md", ".json", ".txt", ".toml")



def spaced(phrase):
    """`phrase` as a regex whose spaces also match a line wrap."""
    return r"\s+".join(re.escape(word) for word in phrase.split(" "))


_command_res = [re.compile(r"\b" + spaced(p) + r"\b") for p in RETIRED_COMMAND_PHRASES] + [
    re.compile(r) for r in RETIRED_COMMAND_REGEXES
]
# Prose in a doc comment says "a mission run"; only a phrase that opens a code span names a verb there.
_doc_command_res = [re.compile("(?<=`)" + spaced(p) + r"\b") for p in RETIRED_COMMAND_PHRASES]
_verb_re = re.compile(r"darkmux\s+(?:" + "|".join(spaced(v) for v in RETIRED_VERBS) + r")\b")

TOKEN_RE = re.compile(
    r'''(?P<doc>//(?:/(?!/)|!)[^\n]*(?:\n[ \t]*//(?:/(?!/)|!)[^\n]*)*)'''
    r'''|//[^\n]*'''
    r'''|(?P<docblock>/\*[*!](?!/).*?\*/)|/\*.*?\*/'''
    r'''|(?<![A-Za-z0-9_])b?r(?P<hashes>\#*)"(?P<raw>.*?)"(?P=hashes)'''
    r'''|"(?P<str>(?:\\.|[^"\\])*)"'''
    r"""|'(?:\\.[^']{0,8}|[^\\'])'""",
    re.S,
)
# What a reader never sees: a continuation, an escaped newline or tab, and a wrapped doc line's own marker.
STRING_JOINT = re.compile(r"\\\n\s*|\\[nrt]")
DOC_JOINT = re.compile(r"\n[ \t]*(?://[/!]|\*(?!/))")


def docs_pattern():
    """The docs guard's `grep -E` pattern (ci.yml)."""
    return "darkmux (" + "|".join(RETIRED_VERBS) + r")\b"


def crate_src_roots():
    roots = list(ROOTS)
    crates = "crates"
    if os.path.isdir(crates):
        for d in sorted(os.listdir(crates)):
            s = os.path.join(crates, d, "src")
            if os.path.isdir(s):
                roots.append(s)
    return roots


def first_hit(text, commands=_command_res):
    """(matched text, offset) of the first retired verb in `text`, or None."""
    found = [(m.start(), m.group(0)) for m in (cre.search(text) for cre in [*commands, _verb_re]) if m]
    if not found:
        return None
    col, hit = min(found)
    return (hit, col)


def visible_texts(source):
    """(text, source offset, what joins its lines) of every string literal and doc comment, as written."""
    for m in TOKEN_RE.finditer(source):
        for group, joint in (("str", STRING_JOINT), ("raw", None), ("doc", DOC_JOINT), ("docblock", DOC_JOINT)):
            if m.group(group) is not None:
                yield m.group(group), m.start(group), joint


def unwrapped(text, joint):
    """`text` as it is read, and the offset in `text` of each of its characters."""
    if joint is None:
        return text, range(len(text))
    chars, at, i = [], [], 0
    for m in joint.finditer(text):
        chars.append(text[i:m.start()])
        at.extend(range(i, m.start()))
        if not m.group(0).startswith("\\\n"):
            chars.append("\n")
            at.append(m.start())
        i = m.end()
    chars.append(text[i:])
    at.extend(range(i, len(text)))
    return "".join(chars), at


def rust_hits(source):
    """(line, first line of its text, matched text), 1-based, for every string
    literal or doc comment that names a retired verb."""
    for text, start, joint in visible_texts(source):
        read, at = unwrapped(text, joint)
        commands = _doc_command_res if joint is DOC_JOINT else _command_res
        base = 0
        while True:
            hit = first_hit(read[base:], commands)
            if hit is None:
                break
            offset = base + hit[1]
            yield source.count("\n", 0, start + at[offset]) + 1, source.count("\n", 0, start) + 1, " ".join(hit[0].split())
            base = offset + len(hit[0])


def prose_hits(source):
    """`rust_hits` for a shipped artifact: every line is read."""
    for lineno, line in enumerate(source.splitlines(), 1):
        hit = first_hit(line)
        if hit is not None:
            yield lineno, lineno, hit[0]


def artifact_paths():
    paths = [f for f in ARTIFACT_FILES if os.path.isfile(f)]
    for root in ARTIFACT_ROOTS:
        for dirpath, dirnames, filenames in os.walk(root):
            dirnames[:] = [d for d in dirnames if os.path.join(dirpath, d) not in ARTIFACT_EXCLUDE]
            paths.extend(os.path.join(dirpath, fn) for fn in filenames if fn.endswith(ARTIFACT_EXTS))
    return sorted(paths)


def source_paths():
    for root in crate_src_roots():
        for dirpath, _, filenames in os.walk(root):
            for fn in filenames:
                if fn.endswith(".rs"):
                    yield os.path.join(dirpath, fn), rust_hits
    for path in artifact_paths():
        yield path, prose_hits


def allowed(lines, lineno):
    """The marker is on 1-based line `lineno` or the one above it."""
    return any(ALLOW_MARKER in line for line in lines[max(lineno - 2, 0):lineno])


def unexplained(source, finder):
    """The findings in one file that carry no marker."""
    lines = source.splitlines()
    return [
        (lineno, text, lines[lineno - 1])
        for lineno, first, text in finder(source)
        if not allowed(lines, lineno) and not allowed(lines, first)
    ]


def scan():
    findings = []
    for path, finder in source_paths():
        with open(path, encoding="utf-8", errors="replace") as fh:
            source = fh.read()
        findings += [(path, lineno, text, line) for lineno, text, line in unexplained(source, finder)]
    return findings


SELF_TEST_CASES = [
    # (source, the lines that must be reported)
    ('println!("run darkmux crew list");', [1]),
    ('/// Run `darkmux status` first.\nfn a() {}', [1]),
    ("//! See `mission ship`.", [1]),
    ("/// Start with `darkmux mission\n/// run` and wait.", [1]),
    ("/** Run `darkmux lessons`. */", [1]),
    ('bail!(\n    "use darkmux \\\n     profiles to see them"\n);', [2]),
    ('let t = "first\\nmission ship";', [1]),
    ('let t = r#"{\n  "hint": "darkmux lab runs"\n}"#;', [2]),
    ('let t = "darkmux swap"; let u = "darkmux model";', [1, 1]),
    ("let t = \"`dm lab run` can't\";", [1]),
    ("/// A mission run: its id is the mission id.", []),
    ("// darkmux crew is gone", []),
    ("//// darkmux crew", []),
    ("/* darkmux crew */", []),
    ("let q = '\"'; // darkmux crew \"", []),
    ("fn darkmux_crew<'a>(x: &'a str) {} // \"", []),
    ('"darkmux machine status, darkmux profile scan, darkmux memory lesson, darkmux lab run x"', []),
    ('"the pr-reviewer role; darkmux pr-reviewer"', []),
    ('// drift-guard:allow crew — asserts the retirement\nlet t = "darkmux crew";', []),
    ('// drift-guard:allow crew — a fixture\nlet t = r#"{\n "a": "darkmux crew"}"#;', []),
    ('let t = "darkmux crew"; // drift-guard:allow crew — a reason', []),
]


def self_test():
    for source, want in SELF_TEST_CASES:
        got = [lineno for lineno, _text, _line in unexplained(source, rust_hits)]
        assert got == want, f"expected {want}, got {got} for:\n{source}"
    docs = re.compile(docs_pattern())
    for verb in RETIRED_VERBS:
        assert docs.search(f"darkmux {verb} x") and first_hit(f"darkmux {verb} x"), verb
    assert not docs.search("darkmux machine status")
    print(f"rs-drift-guard self-test passed: {len(SELF_TEST_CASES)} cases, {len(RETIRED_VERBS)} verbs shared with the docs guard")


def main():
    if "--self-test" in sys.argv:
        self_test()
        return 0
    if "--docs-pattern" in sys.argv:
        print(docs_pattern())
        return 0
    findings = scan()
    if findings:
        print(
            "::error::Retired verb in a .rs string literal, a doc comment or a shipped artifact (#1469, #2497) — a help/error/"
            "hint/banner string still names a verb retired on the 2.0 arc. Fix the "
            "string to the current verb, or, if this is a legitimate reference (a "
            "test asserting the retirement, a noun use), add an inline "
            f"`// {ALLOW_MARKER} <verb> — <reason>` marker on the line or the line above."
        )
        for path, lineno, text, line in findings:
            print(f"{path}:{lineno}: [{text}] {line.strip()}")
        return 1
    print("rs drift guard passed: no retired verbs in .rs string literals, doc comments or shipped artifacts")
    return 0


if __name__ == "__main__":
    sys.exit(main())
