#!/usr/bin/env bash
# Keep a mutated test from taking the runner down with it (Linux only, #3710).
#
#   setup        once per job: make the memory group, prove the containment, and
#                print the NAME=VALUE that starts every test through `run`
#   join         move the calling shell, and all it starts, into the memory group
#   run <argv>   run one test binary contained; its exit code is the result
#
# A mutant can signal every process with `kill(-1)`, lose the kill that ends a
# forking child, or allocate forever. So each test gets its own PID namespace,
# which ends with it; 4 GiB of data per process (not RLIMIT_AS, since glibc
# reserves address space it never uses); and the first place in line when memory
# runs out. The group bounds the sum of all of them, all but 3 GiB of the runner.
set -euo pipefail

SELF=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/$(basename "${BASH_SOURCE[0]}")
GROUP=/sys/fs/cgroup/darkmux-mutants
CAP=$((4 << 30))
RESERVED=$((3 << 30))

fail() {
  echo "::error::mutation containment: $1" >&2
  exit 1
}

run() {
  echo 1000 > /proc/self/oom_score_adj
  # The inner `sh` is the namespace's PID 1, so the test itself is not.
  exec unshare --user --map-current-user --pid --fork --kill-child --mount-proc \
    sh -c 'prlimit --data='"$CAP"' -- "$@"; exit $?' sh "$@"
}

join() {
  echo "$PPID" | sudo tee "$GROUP/cgroup.procs" > /dev/null
  grep -q "/${GROUP##*/}\$" "/proc/$PPID/cgroup" || fail "the step's shell did not join $GROUP"
  echo "memory group: $(cat "$GROUP/memory.max") bytes for this step" >&2
}

prove() {
  local dir bystander before after code=0
  dir=$(mktemp -d)

  "$SELF" run sh -c '[ "$(cat /proc/self/oom_score_adj)" = 1000 ] && exit 7' || code=$?
  [ "$code" = 7 ] || fail "a test's exit code or memory priority was lost (got $code, want 7)"

  sleep 60 &
  bystander=$!
  "$SELF" run python3 -c 'import os; os.kill(-1, 15)' || true
  kill -KILL "$bystander" 2> /dev/null || true
  code=0
  wait "$bystander" 2> /dev/null || code=$?
  # 137 is this SIGKILL; 143 would be the test's SIGTERM.
  [ "$code" = 137 ] || fail "a test's kill(-1) reached a process outside it"

  "$SELF" run sh -c 'setsid sh -c "while :; do echo x >> \"$1\"; sleep 0.05; done" sh "$1" & sleep 0.5' sh "$dir/beat"
  before=$(wc -c < "$dir/beat")
  sleep 0.5
  after=$(wc -c < "$dir/beat")
  [ "$before" = "$after" ] || fail "a process a test left behind is still running"

  if "$SELF" run python3 -c "bytearray($CAP)" 2> /dev/null; then
    fail "a test allocated more than its cap"
  fi
  echo "mutation containment: proved" >&2
}

setup() {
  local triple limit userns=/proc/sys/kernel/apparmor_restrict_unprivileged_userns
  # (#3575) Ubuntu's AppArmor blocks the unprivileged user namespaces `run` needs.
  if [ -e "$userns" ]; then
    echo 0 | sudo tee "$userns" > /dev/null
  fi
  limit=$(($(awk '/^MemTotal:/ {print $2}' /proc/meminfo) * 1024 - RESERVED))
  sudo mkdir -p "$GROUP"
  [ -e "$GROUP/memory.max" ] || echo +memory | sudo tee /sys/fs/cgroup/cgroup.subtree_control > /dev/null
  echo "$limit" | sudo tee "$GROUP/memory.max" > /dev/null
  prove
  triple=$(rustc -vV | sed -n 's/^host: //p' | tr 'a-z-' 'A-Z_')
  echo "CARGO_TARGET_${triple}_RUNNER=$SELF run"
}

case "${1:-}" in
  setup | join) "$1" ;;
  run) shift && run "$@" ;;
  *) fail "usage: ci-mutants-contain.sh setup | join | run <argv>" ;;
esac
