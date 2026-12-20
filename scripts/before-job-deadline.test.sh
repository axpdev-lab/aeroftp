#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
#
# Tests for before-job-deadline.sh: the deadline it reads, the margin it
# refuses to start under, the exit status it passes on, a command that
# ignores SIGTERM, and a failure through the `| tee` pipeline the workflow
# runs it in. The clock is set (AERORSYNC_DEADLINE_NOW), so the boundary
# cases do not depend on when they run; the two that stop a command take
# a few real seconds.
#
# Usage:
#   before-job-deadline.test.sh
#
set -uo pipefail
helper="$(cd "$(dirname "$0")" && pwd)/before-job-deadline.sh"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
fails=0

# check <name> <expected exit> <actual exit>
check() {
  if [ "$2" = "$3" ]; then
    echo "ok   $1"
  else
    echo "FAIL $1: exit $3, expected $2"
    fails=$((fails + 1))
  fi
}

# at <deadline> <command...>: the helper with the clock at 1000.
at() {
  local deadline="$1"
  shift
  AERORSYNC_JOB_DEADLINE="$deadline" AERORSYNC_DEADLINE_NOW=1000 "$helper" "$@" >"$work/out" 2>&1
}

env -u AERORSYNC_JOB_DEADLINE "$helper" touch "$work/unset" >"$work/out" 2>&1
status=$?
check "an unset deadline is refused (non-zero)" 0 "$([ "$status" -ne 0 ]; echo $?)"
grep -q 'AERORSYNC_JOB_DEADLINE' "$work/out"
check "an unset deadline is named" 0 $?
check "an unset deadline runs nothing" 1 "$([ -e "$work/unset" ]; echo $?)"

at 900 touch "$work/expired"
check "an expired deadline is refused" 1 $?
check "an expired deadline runs nothing" 1 "$([ -e "$work/expired" ]; echo $?)"

at 1059 touch "$work/short"
check "59 seconds left is refused" 1 $?
check "59 seconds left runs nothing" 1 "$([ -e "$work/short" ]; echo $?)"

at 1060 touch "$work/boundary"
check "60 seconds left runs the command" 0 $?
check "60 seconds left ran it" 0 "$([ -e "$work/boundary" ]; echo $?)"

at 2000 true
check "a command that succeeds passes 0" 0 $?

at 2000 bash -c 'exit 3'
check "a command that fails passes its status" 3 $?

started=$(date +%s)
AERORSYNC_DEADLINE_MIN_LEFT=1 at 1002 sleep 30
check "a command at the deadline is stopped (124)" 124 $?
grep -q '::error::stopped at the job deadline (exit 124)' "$work/out"
check "the stop is reported" 0 $?

AERORSYNC_DEADLINE_MIN_LEFT=1 AERORSYNC_DEADLINE_KILL_AFTER=1 \
  at 1002 bash -c 'trap "" TERM; sleep 30'
check "a command that ignores SIGTERM is killed (137)" 137 $?
grep -q '::error::stopped at the job deadline (exit 137)' "$work/out"
check "the kill is reported" 0 $?
check "both stops took seconds, not the commands' 30" 0 \
  "$([ $(( $(date +%s) - started )) -lt 20 ]; echo $?)"

# The shape of the workflow's steps: `bash -e`, `set -o pipefail`, the
# helper piped to tee. The helper's status, not tee's, ends the step.
AERORSYNC_JOB_DEADLINE=2000 AERORSYNC_DEADLINE_NOW=1000 \
  bash -e -c 'set -o pipefail; "$1" bash -c "exit 5" | tee "$2" >/dev/null' _ "$helper" "$work/log"
check "a failure goes through the tee pipeline" 5 $?

if [ "$fails" -ne 0 ]; then
  echo "::error::before-job-deadline.sh: $fails check(s) failed"
  exit 1
fi
echo "before-job-deadline.sh: all checks passed"
