#!/bin/bash
# perfcall.sh BIN VARIANT KIB K...: per-call instructions, branches, branch
# misses and cycles of the skip-probe binary, pinned to core 3.
# Use KIB >= 1024: on smaller haystacks the branch predictor learns the input.
set -e
bin=$1; shift; variant=$1; shift; kib=$1; shift
calls_file=$(mktemp); trap 'rm -f "$calls_file"' EXIT
for k in "$@"; do
  reps=$(( 400 * 1024 / kib / k )); [ $reps -lt 2 ] && reps=2
  out=$(taskset -c 3 perf stat -x, -e instructions:u,branches:u,branch-misses:u,cycles:u \
    "$bin" "$variant" "$k" "$reps" "$kib" 2>&1 >"$calls_file")
  calls=$(cat "$calls_file")
  echo "$out" | awk -F, -v calls="$calls" -v k="$k" -v v="$variant" '
    /instructions/ {i=$1} /branches/ {b=$1} /branch-misses/ {m=$1} /cycles/ {c=$1}
    END {printf "%-9s k=%-3d ins/call=%6.1f br/call=%5.1f miss/call=%5.2f cyc/call=%6.1f\n", v, k, i/calls, b/calls, m/calls, c/calls}'
done
