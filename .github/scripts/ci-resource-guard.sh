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
# without the cap a healthy build goes that low too, and would be killed.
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

# True when the machine is under one of the two floors.
under_floor() {
  local avail=$1 swapfree=$2
  [ $((avail + swapfree)) -lt "$FLOOR_MB" ] && return 0
  [ "$avail" -lt "$RAM_FLOOR_MB" ] && [ -n "$(cat "$CAP_CGROUP/cgroup.procs" 2>/dev/null)" ]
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
    echo "::warning::GUARD memory floor reached: avail=${avail}MB swapfree=${swapfree}MB"
    ps -eo pid=,rss=,args= --sort=-rss | head -20 | awk '{printf "GUARD  pid=%s rss=%dMB ", $1, $2/1024; $1=""; $2=""; print substr($0, 1, 300)}'
    victim=$(ps -eo pid=,comm= --sort=-rss | awk '$2 !~ /^Runner\./ {print $1; exit}')
    if [ -n "$victim" ]; then
      echo "GUARD threads of pid ${victim}:"
      for t in /proc/"$victim"/task/*/comm; do cat "$t" 2>/dev/null; done | sort | uniq -c | sort -rn | head -40 | sed 's/^/GUARD   /'
      signal_victim "$victim"
    fi
  fi
  sleep "$INTERVAL"
done
