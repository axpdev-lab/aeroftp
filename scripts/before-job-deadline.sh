#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
#
# Run a command, killing it before the job's own timeout.
#
# GitHub cancels a job at its `timeout-minutes`, and the log of a job
# cancelled that way is not kept (BlobNotFound): a test that hangs then
# leaves no trace of which one it was. A step `timeout-minutes` does not
# fix that on its own, because it counts from the step's start, and a step
# that starts late still runs into the job cap. This counts from the job's
# deadline instead, recorded by the job's first step:
#
#   echo "AERORSYNC_JOB_DEADLINE=$(( $(date +%s) + <cap minutes> * 60 - <margin> ))" >> "$GITHUB_ENV"
#
# so the command is stopped in time for the step to fail with its output,
# libtest's "has been running for over 60 seconds" lines included, and for
# the cleanup steps after it to run.
#
# Usage:
#   before-job-deadline.sh <command> [args...]
#
# Tests: before-job-deadline.test.sh, which sets the clock
# (AERORSYNC_DEADLINE_NOW), the margin a command needs to start
# (AERORSYNC_DEADLINE_MIN_LEFT, 60 seconds) and the grace before a command
# that ignores SIGTERM is killed (AERORSYNC_DEADLINE_KILL_AFTER, 30 seconds).
#
set -euo pipefail
: "${AERORSYNC_JOB_DEADLINE:?not set, the first step of the job records it}"
now="${AERORSYNC_DEADLINE_NOW:-$(date +%s)}"
min_left="${AERORSYNC_DEADLINE_MIN_LEFT:-60}"
kill_after="${AERORSYNC_DEADLINE_KILL_AFTER:-30}"
left=$(( AERORSYNC_JOB_DEADLINE - now ))
if [ "$left" -lt "$min_left" ]; then
  echo "::error::only ${left}s left before the job deadline, not starting: $*"
  exit 1
fi
echo "before-job-deadline: ${left}s left for: $*"
status=0
timeout -k "$kill_after" "$left" "$@" || status=$?
if [ "$status" -eq 124 ] || [ "$status" -eq 137 ]; then
  echo "::error::stopped at the job deadline (exit $status): $*"
fi
exit "$status"
