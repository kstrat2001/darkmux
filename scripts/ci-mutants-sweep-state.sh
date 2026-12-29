#!/usr/bin/env bash
# The nightly sweep's state: one file, on a branch of its own.
#
#   read FILE    write it to FILE; no FILE when no sweep has recorded yet
#   write FILE   push FILE as the branch's next commit
set -euo pipefail
BRANCH=refs/heads/mutation-sweep

read_state() {
  local code=0
  git ls-remote --exit-code origin "$BRANCH" > /dev/null || code=$?
  # 2 is "no such branch". Any other failure must not read as a fresh start.
  [ "$code" != 2 ] || return 0
  [ "$code" = 0 ] || return "$code"
  git fetch --quiet origin "$BRANCH"
  git show FETCH_HEAD:state.json > "$1"
}

write_state() {
  local tip tree commit
  tip=$(git ls-remote origin "$BRANCH" | cut -f1)
  [ -z "$tip" ] || git fetch --quiet origin "$BRANCH"
  tree=$(printf '100644 blob %s\tstate.json\n' "$(git hash-object -w "$1")" | git mktree)
  commit=$(git -c user.name="github-actions[bot]" \
    -c user.email="41898282+github-actions[bot]@users.noreply.github.com" \
    commit-tree "$tree" ${tip:+-p "$tip"} -m "mutation sweep state")
  git push --quiet origin "$commit:$BRANCH"
}

case "${1:-}" in
  read) read_state "$2" ;;
  write) write_state "$2" ;;
  *) echo "usage: ci-mutants-sweep-state.sh read|write FILE" >&2 && exit 2 ;;
esac
