#!/bin/bash
# Read-only qualification of the hosted GUI domain before running a witness.
set -euo pipefail
: "${RUNNER_TEMP:?RUNNER_TEMP must identify the runner isolated temporary directory}"
mkdir -p "$RUNNER_TEMP/witness/probe"
{
  sw_vers
  uname -m
  printf 'uid=%s\n' "$(id -u)"
  launchctl print "gui/$(id -u)"
} 2>&1 | tee "$RUNNER_TEMP/witness/probe/runner.txt"
test "$(uname -m)" = arm64
test "$(sw_vers -productVersion | cut -d. -f1)" = 27
