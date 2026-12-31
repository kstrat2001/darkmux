#!/usr/bin/env python3
# action-pin-guard.py (#3803): every action a workflow runs is named by commit,
# never by a tag or branch its owner can move.
#
# A `uses` key passes on a line of its own (after any `- `), in one of these shapes:
#   uses: owner/repo[/path]@<40-hex commit>  # <the version it is>
#   uses: docker://image@sha256:<64-hex>  # <version>
#   uses: ./path
# Any other `uses` key fails wherever it sits on a line: inside `{...}` or `[...]`,
# after an anchor or a tag, or with a value this guard cannot read. Comments, a
# `run:` line and the text of a `key: |` or `key: >` block are not keys, so not read.
#
# Reads lines, not YAML, and does not check:
#   * that the version in the comment is the one the commit is;
#   * `container:` and `services:` images, or what an action itself runs;
#   * a key spelled with escapes (`"\x75ses"`).
#
# To bump one, resolve the new tag to its commit (an annotated tag names a tag
# object first, so read the commit it points at) and change both halves:
#   gh api repos/<owner>/<repo>/commits/<tag> --jq .sha
#
# Stdlib only. `--self-test` proves each shape can fail before trusting a pass.

import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
KEY = re.compile(r"""(?<![\w.$/-])(?:["']?uses["']?\s*:|\?\s+["']?uses["']?\s*$)""")
ALONE = re.compile(r"""^\s*(?:-\s+)*["']?uses["']?\s*:(?:\s+(.*))?$""")
BLOCK = re.compile(r"""^(\s*(?:-\s+)*)["']?[\w.-]+["']?\s*:\s+[|>][-+0-9]*\s*(?:#.*)?$""")
RUN = re.compile(r"""^\s*(?:-\s+)?["']?run["']?\s*:\s+(?![\[{&!*])\S""")
COMMENT = re.compile(r"(?:^|\s)#")
OWN = re.compile(r"""^["']?\./\S*["']?(?:\s+#.*)?$""")
PINNED = re.compile(
    r"^(?:[\w.-]+/[\w.-]+(?:/[\w./-]+)?@[0-9a-f]{40}|docker://[^\s@]+@sha256:[0-9a-f]{64})\s+#\s*\S.*$"
)


def without_comment(line):
    """The line up to its comment; whole when a quote or a backslash leaves a `#` in doubt."""
    for m in COMMENT.finditer(line):
        before = line[: m.start()]
        if "\\" not in before and before.count('"') % 2 == 0 and before.count("'") % 2 == 0:
            return before
    return line


def key_lines(text):
    """(line number, line) of each line that is not the text of a block, a `run:` or a comment."""
    block = None
    for number, line in enumerate(text.splitlines(), 1):
        if block is not None and (not line.strip() or len(line) - len(line.lstrip()) > block):
            continue
        opens = BLOCK.match(line)
        block = len(opens.group(1)) if opens else None
        if not RUN.match(line):
            yield number, line


def uses_in(text):
    """(line number, its value, or None when it does not stand alone) of each `uses` key."""
    for number, line in key_lines(text):
        keys = KEY.findall(without_comment(line))
        alone = ALONE.match(line) if len(keys) == 1 else None
        for _ in keys:
            yield number, (alone.group(1) or "").strip() if alone else None


def unpinned(text):
    """(line number, value) of each `uses` that names no commit, or names one without its version."""
    return [
        (number, "(not on a line of its own)" if value is None else value)
        for number, value in uses_in(text)
        if value is None or not (OWN.match(value) or PINNED.match(value))
    ]


def workflow_files():
    for folder, _, names in os.walk(os.path.join(ROOT, ".github")):
        yield from (os.path.join(folder, n) for n in sorted(names) if n.endswith((".yml", ".yaml")))


def scan():
    files = list(workflow_files())
    uses = 0
    bad = []
    for path in files:
        with open(path, encoding="utf-8") as f:
            text = f.read()
        uses += sum(1 for _ in uses_in(text))
        bad += [(os.path.relpath(path, ROOT), n, value) for n, value in unpinned(text)]
    if not uses:
        sys.exit("action-pin-guard: found no `uses:` at all, so it is reading the wrong place")
    if bad:
        print("action-pin-guard: name each action by its commit, with its version after it:", file=sys.stderr)
        for path, number, value in bad:
            print(f"  {path}:{number}: uses: {value}", file=sys.stderr)
        print("  want: uses: owner/repo@<40-character commit> # v1.2.3 (see this script's header)", file=sys.stderr)
        sys.exit(1)
    print(f"action-pin guard passed: {uses} actions in {len(files)} files, each named by its commit")


SHA = "0123456789abcdef0123456789abcdef01234567"
CASES = [
    (f"      - uses: a/b@{SHA} # v1.2.3", 0),
    (f"        uses: a/b/sub/dir@{SHA}  # v1", 0),
    (f"uses: docker://alpine@sha256:{'0' * 64} # 3.20", 0),
    ("uses: ./.github/actions/here", 0),
    ("# uses: a/b@v1", 0),
    ("run: echo this step uses a tag", 0),
    ("      - uses: a/b@v1", 1),
    ("      - uses: a/b@v1 # v1.2.3", 1),
    ("uses: actions/checkout@v4", 1),
    ("uses: a/b@main", 1),
    ("uses: a/b", 1),
    (f"uses: a/b@{SHA}", 1),
    (f"uses: a/b@{SHA} #", 1),
    (f"uses: a/b@{SHA[:12]} # v1", 1),
    (f"uses: a/b@{SHA}0 # v1", 1),
    ("uses: docker://alpine:3.20 # 3.20", 1),
    ('uses: "a/b@v1"', 1),
    ('"uses": a/b@v1', 1),
    ("- {uses: a/b@v1}", 1),
    ("- {name: x, uses: a/b@v1}", 1),
    ("uses: >-", 1),
    ("uses:", 1),
    ("    steps: [{uses: evil/x@main}]", 1),
    ("      - &s {uses: a/b@v1}", 1),
    ("      - &s", 0),
    ("  j: {runs-on: x, steps: [{uses: a/b@v1}, {uses: c/d@v2}]}", 2),
    ("      - !!map {uses: a/b@v1}", 1),
    ("      - ? uses\n        : a/b@v1", 1),
    (f"    steps: [{{uses: a/b@{SHA}}}] # v1", 1),
    ("      - run: |\n          echo uses: a/b@v1\n          uses: a/b@v1\n\n          more\n      - uses: a/b@v2", 1),
    ("      - run: >-\n          uses: a/b@v1\n        env:\n          A: b\n        uses: a/b@v2", 1),
    ("      - name: x # uses: a/b@v1", 0),
    ("      - run: 'echo uses: a/b@v1'", 0),
    ("      - {run: 'echo', uses: a/b@v1}", 1),
    ("  reuses: a/b@v1", 0),
    ("  run: {steps: [{uses: a/b@v1}]}", 1),
    ('  - {"uses":"a/b@v1"}', 1),
    ('  - {name: "a #b", uses: a/b@v1}', 1),
    ('  - {name: "a\\" #b", uses: a/b@v1}', 1),
    ("  - {name: 'it''s #b', uses: a/b@v1}", 1),
    ("    env: |\n      x\n    steps:\n      - uses: a/b@v1", 1),
]


def self_test():
    wrong = [(text, want, len(unpinned(text))) for text, want in CASES if len(unpinned(text)) != want]
    for text, want, got in wrong:
        print(f"self-test: {text!r} gave {got} finding(s), want {want}", file=sys.stderr)
    if wrong:
        sys.exit(1)
    print(f"action-pin-guard self-test passed: {len(CASES)} cases")


if __name__ == "__main__":
    self_test() if "--self-test" in sys.argv[1:] else scan()
