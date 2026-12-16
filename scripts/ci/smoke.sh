#!/bin/sh
# Runs memwhy on a throwaway process and checks the one promise that is cheap
# to check anywhere: the buckets add up to the resident size, exactly.
#
# Usage: scripts/ci/smoke.sh COMMAND [ARGUMENT...]
#
# COMMAND is whatever starts memwhy, so the same check covers a plain binary,
# a binary under sudo and a container:
#   scripts/ci/smoke.sh sudo target/release/memwhy
#   scripts/ci/smoke.sh docker run --rm --pid=host --cap-add SYS_PTRACE memwhy:ci
#
# The script appends `--json PID` to the command. It needs jq.
set -eu

if [ "$#" -eq 0 ]; then
    echo "usage: smoke.sh COMMAND [ARGUMENT...]" >&2
    exit 2
fi
if ! command -v jq >/dev/null 2>&1; then
    echo "smoke.sh: jq is required" >&2
    exit 2
fi

out=$(mktemp)
sleep 300 &
target=$!
trap 'kill "$target" 2>/dev/null || true; rm -f "$out"' EXIT INT TERM

status=0
"$@" --json "$target" >"$out" || status=$?
if [ "$status" -ne 0 ]; then
    echo "smoke: memwhy exited with status $status; its output was:" >&2
    cat "$out" >&2
    exit 1
fi

# rss_bytes must be positive, equal the sum of the buckets, and the report
# must say it could read the process (a refused read would give a hollow
# report with zero resident bytes explained).
if ! jq -e '
    .rss_bytes > 0
    and .rss_bytes == ([.buckets[].bytes] | add)
    and .coverage.memory_readable == true
' "$out" >/dev/null; then
    echo "smoke: the report does not add up or the process was not readable:" >&2
    jq '{rss_bytes, bucket_sum: ([.buckets[].bytes] | add), coverage}' "$out" >&2 || cat "$out" >&2
    exit 1
fi

rss=$(jq -r '.rss_bytes' "$out")
echo "smoke: ok, $rss resident bytes, buckets add up exactly"
