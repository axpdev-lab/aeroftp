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
# Usage: ci-resource-guard.sh &   (from the step that does the heavy work)
set -u
INTERVAL=${GUARD_INTERVAL:-15}
FLOOR_MB=${GUARD_FLOOR_MB:-1200}

meminfo() { awk -v k="$1" '$1==k":"{print int($2/1024)}' /proc/meminfo; }

# One line about the machine, so a slow or small runner can be told apart
# from a regression when two runs of the same commit differ.
echo "GUARD machine: $(awk -F': ' '/^model name/{print $2; exit}' /proc/cpuinfo) nproc=$(nproc) mem=$(meminfo MemTotal)MB swap=$(meminfo SwapTotal)MB"

while true; do
  avail=$(meminfo MemAvailable)
  swapfree=$(meminfo SwapFree)
  load=$(cut -d' ' -f1 /proc/loadavg)
  top3=$(ps -eo rss=,comm= --sort=-rss | head -3 | awk '{printf "%s:%dMB ", $2, $1/1024}')
  echo "GUARD $(date -u +%H:%M:%S) avail=${avail}MB swapfree=${swapfree}MB load=${load} ${top3}"
  if [ $((avail + swapfree)) -lt "$FLOOR_MB" ]; then
    echo "::warning::GUARD memory floor reached: avail=${avail}MB swapfree=${swapfree}MB"
    ps -eo pid=,rss=,args= --sort=-rss | head -20 | awk '{printf "GUARD  pid=%s rss=%dMB ", $1, $2/1024; $1=""; $2=""; print substr($0, 1, 300)}'
    victim=$(ps -eo pid=,comm= --sort=-rss | awk '$2 !~ /^Runner\./ {print $1; exit}')
    if [ -n "$victim" ]; then
      echo "GUARD threads of pid ${victim}:"
      for t in /proc/"$victim"/task/*/comm; do cat "$t" 2>/dev/null; done | sort | uniq -c | sort -rn | head -40 | sed 's/^/GUARD   /'
      echo "::error::GUARD killed pid ${victim} ($(tr '\0' ' ' < /proc/"$victim"/cmdline 2>/dev/null | cut -c1-200)) to keep the runner alive"
      kill -9 "$victim" 2>/dev/null
    fi
  fi
  sleep "$INTERVAL"
done
