#!/usr/bin/env bash
# Run a heavy build under a memory cap, so that it cannot starve the runner.
#
# Compiling the aeroftp lib tests takes more memory than a 16 GB runner has.
# Without a cap the build takes all of it, the runner's own agent stops
# answering, and GitHub reports "The hosted runner lost communication with the
# server" and discards the log. Under a cgroup v2 cap only the build swaps, the
# rest of the machine keeps its memory, and a build that outgrows the cap plus
# the swap fails in this step with a named cause.
#
# Usage: with-memory-cap.sh <command> [args...]
# MEMORY_CAP sets the cap as memory.max takes it (default 12G). The figures
# behind the default are in the steps that use this script.
#
# Best effort: where the cap cannot be set, the command runs without it, with a
# warning. The command's exit status is always this script's exit status. Its own
# lines go to stderr: the caller may discard or parse the command's output.
set -u
CAP=${MEMORY_CAP:-12G}
# ci-resource-guard.sh reads the same directory. The override is for the tests.
CGROUP=${MEMORY_CAP_CGROUP:-/sys/fs/cgroup/build-memory-cap}

if [ $# -eq 0 ]; then
  echo "usage: with-memory-cap.sh <command> [args...]" >&2
  exit 2
fi

# This shell moves itself into the group, and the command inherits it. What
# the step started before (the guard) stays outside.
enter_cap() {
  { [ -d "$CGROUP" ] || sudo -n mkdir "$CGROUP"; } \
    && echo "$CAP" | sudo -n tee "$CGROUP/memory.max" >/dev/null \
    && echo $$ | sudo -n tee "$CGROUP/cgroup.procs" >/dev/null
}

if ! enter_cap; then
  echo "::warning::could not cap the build's memory at $CAP; it runs without a cap" >&2
  exec "$@"
fi

echo "CAP memory.max=$CAP" >&2
"$@"
status=$?

# From here on this script starts no other process. It is still in the group,
# and ci-resource-guard.sh, which leaves only this script alone, could kill a
# reader of the counters and lose the message below.
# Sets REPLY to a counter in MB, or to "?" where it cannot be read.
read_mb() {
  REPLY=
  { read -r REPLY < "$CGROUP/$1"; } 2>/dev/null
  if [[ $REPLY =~ ^[0-9]+$ ]]; then REPLY=$((REPLY / 1048576)); else REPLY='?'; fi
}
read_mb memory.peak
peak=$REPLY
read_mb memory.swap.peak
swap_peak=$REPLY
killed=
{
  while read -r event count; do
    if [ "$event" = oom_kill ]; then killed=$count; fi
  done < "$CGROUP/memory.events"
} 2>/dev/null
echo "CAP peak=${peak}MB swap_peak=${swap_peak}MB oom_kill=${killed:-?} exit=$status" >&2
if [ "${killed:-0}" -gt 0 ]; then
  echo "::error::the build outgrew its memory cap ($CAP) plus the swap, and the kernel killed $killed of its processes" >&2
fi
exit "$status"
