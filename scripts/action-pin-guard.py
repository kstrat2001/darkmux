#!/usr/bin/env python3
# action-pin-guard.py (#3803): every action a workflow runs is named by commit,
# never by a tag or branch its owner can move.
#
# Passes: `uses: owner/repo[/path]@<40-hex commit>  # <the version it is>`,
# `uses: docker://image@sha256:<64-hex>  # <version>`, and this repo's own
# `uses: ./path`. Anything else on a line with a `uses` key fails, including a
# value this guard cannot read.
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
KEY = re.compile(r"""^\s*(?:-\s*)?(?:\{.*?)?["']?\buses["']?\s*:(?:\s+(.*))?$""")
OWN = re.compile(r"""^["']?\./\S*["']?(?:\s+#.*)?$""")
PINNED = re.compile(
    r"^(?:[\w.-]+/[\w.-]+(?:/[\w./-]+)?@[0-9a-f]{40}|docker://[^\s@]+@sha256:[0-9a-f]{64})\s+#\s*\S.*$"
)


def unpinned(text):
    """(line number, value) of each `uses` that names no commit, or names one without its version."""
    found = []
    for number, line in enumerate(text.splitlines(), 1):
        key = None if line.lstrip().startswith("#") else KEY.match(line)
        if key:
            value = (key.group(1) or "").strip()
            if not (OWN.match(value) or PINNED.match(value)):
                found.append((number, value))
    return found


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
        uses += sum(1 for line in text.splitlines() if KEY.match(line))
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
