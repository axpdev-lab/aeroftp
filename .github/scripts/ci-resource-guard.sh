#!/usr/bin/env bash
# Diagnostic resource guard for a long instrumented step on a GitHub runner.
#
# Every INTERVAL seconds it prints one line: memory available, swap free,
# load, and the three largest processes. When memory plus free swap falls
# under FLOOR_MB it prints the twenty largest processes with their command
# lines and the libtest thread names of the largest one (libtest names each
# test thread after its test), then kills that process. Killing the largest
# process fails the step with a named cause instead of letting the runner
# starve until GitHub reports "lost communication" and discards the log.
#
# Swap can hide a starving machine from that sum: a runner was lost with 10 GB
# of swap still free. GUARD_RAM_FLOOR_MB adds a floor on available memory
# alone. It counts only while with-memory-cap.sh holds a build under its cap:
# without the cap a healthy build goes that low too, and would be killed. When
# only that floor is reached, only a process of the capped build is killed.
#
# Usage: ci-resource-guard.sh &   (from the step that does the heavy work)
# Sourcing it skips the monitor loop (the tests do that); it still turns on
# set -u and sets the variables below in the calling shell.
set -u
INTERVAL=${GUARD_INTERVAL:-15}
FLOOR_MB=${GUARD_FLOOR_MB:-1200}
RAM_FLOOR_MB=${GUARD_RAM_FLOOR_MB:-0}
CAP_CGROUP=${MEMORY_CAP_CGROUP:-/sys/fs/cgroup/build-memory-cap}

meminfo() { awk -v k="$1" '$1==k":"{print int($2/1024)}' /proc/meminfo; }

cap_procs() { cat "$CAP_CGROUP/cgroup.procs" 2>/dev/null; }

# True when memory plus free swap is under the machine's floor.
machine_low() { [ $(($1 + $2)) -lt "$FLOOR_MB" ]; }

# True when the machine is under one of the two floors.
under_floor() {
  machine_low "$1" "$2" && return 0
  [ "$1" -lt "$RAM_FLOOR_MB" ] && [ -n "$(cap_procs)" ]
}

# Print the pid of the largest process that may be killed: any but the
# runner's own for "machine", only one of the capped build for "cap". The cap
# script is in its own group and is not the build: it stays there for a moment
# after the build ends. Its process name is bash, so its command line tells it.
pick_victim() {
  local members
  members=$(cap_procs | tr '\n' ' ')
  ps -eo pid=,comm=,args= --sort=-rss | awk -v scope="$1" -v members="$members" '
    BEGIN { n = split(members, m, " "); for (i = 1; i <= n; i++) capped[m[i]] = 1 }
    $2 ~ /^Runner\./ { next }
    scope == "cap" && (!($1 in capped) || /\/with-memory-cap\.sh /) { next }
    !found { print $1; found = 1 }'
}

# Send SIGKILL to the chosen process and report what actually happened: the
# process may have exited between the choice and the signal, and a log that
# claims a kill that did not happen would name the wrong cause.
signal_victim() {
  local pid=$1 cmd
  cmd=$(tr '\0' ' ' < /proc/"$pid"/cmdline 2>/dev/null | cut -c1-200)
  if kill -9 "$pid" 2>/dev/null; then
    echo "::error::GUARD sent SIGKILL to pid ${pid} (${cmd:-command line unreadable}) to keep the runner alive"
  else
    echo "::warning::GUARD could not signal pid ${pid} (${cmd:-command line unreadable}): kill failed, the process had exited or is not ours"
    return 1
  fi
}

# Report what fills the machine, then kill one process. With only the floor on
# available memory reached, the victim must be in the capped build, and must
# still be there right before the signal: the build may have ended meanwhile.
act_on_floor() {
  local avail=$1 swapfree=$2 scope=machine victim t
  machine_low "$avail" "$swapfree" || scope=cap
  echo "::warning::GUARD memory floor reached: avail=${avail}MB swapfree=${swapfree}MB"
  ps -eo pid=,rss=,args= --sort=-rss | head -20 | awk '{printf "GUARD  pid=%s rss=%dMB ", $1, $2/1024; $1=""; $2=""; print substr($0, 1, 300)}'
  victim=$(pick_victim "$scope")
  if [ -z "$victim" ]; then
    echo "GUARD no process to signal"
    return 0
  fi
  echo "GUARD threads of pid ${victim}:"
  for t in /proc/"$victim"/task/*/comm; do cat "$t" 2>/dev/null; done | sort | uniq -c | sort -rn | head -40 | sed 's/^/GUARD   /'
  if [ "$scope" = cap ] && ! cap_procs | grep -qx "$victim"; then
    echo "GUARD pid ${victim} is no longer under the cap: no signal sent"
    return 0
  fi
  signal_victim "$victim"
}

if [ "${BASH_SOURCE[0]}" != "$0" ]; then
  return 0
fi

# One line about the machine, so a slow or small runner can be told apart
# from a regression when two runs of the same commit differ.
echo "GUARD machine: $(awk -F': ' '/^model name/{print $2; exit}' /proc/cpuinfo) nproc=$(nproc) mem=$(meminfo MemTotal)MB swap=$(meminfo SwapTotal)MB"

while true; do
  avail=$(meminfo MemAvailable)
  swapfree=$(meminfo SwapFree)
  load=$(cut -d' ' -f1 /proc/loadavg)
  top3=$(ps -eo rss=,comm= --sort=-rss | head -3 | awk '{printf "%s:%dMB ", $2, $1/1024}')
  echo "GUARD $(date -u +%H:%M:%S) avail=${avail}MB swapfree=${swapfree}MB load=${load} ${top3}"
  if under_floor "$avail" "$swapfree"; then
    act_on_floor "$avail" "$swapfree"
  fi
  sleep "$INTERVAL"
done
