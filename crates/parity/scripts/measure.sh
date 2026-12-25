#!/usr/bin/env bash
# Runs a program and writes "MICROSECONDS KILOBYTES" (elapsed time, peak memory) to REPORT.
# usage: measure.sh REPORT PROGRAM [ARGUMENTS]
# Needs bash 5 and GNU time.
set -u
report=$1
shift
start=${EPOCHREALTIME//[!0-9]/}
/usr/bin/time -q -f %M -o "$report.memory" "$@" >/dev/null
status=$?
end=${EPOCHREALTIME//[!0-9]/}
echo "$((end - start)) $(tail -n 1 "$report.memory")" >"$report"
exit "$status"
