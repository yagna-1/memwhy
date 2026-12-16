#!/usr/bin/env bash
# Repeats the glibc truth checks on every glibc found in a lab folder and
# prints one table: a row per case, a column per glibc, each cell the error of
# memwhy against the program's own count (or the predicted-versus-real error of
# malloc_trim), or FAIL.
#
# Usage: MEMWHY_GLIBC_LAB=/path/to/folder tests/truth/matrix.sh [case filter...]
#
# The folder holds one install directory per version, named glibc-VERSION
# (for example glibc-2.35), each with lib/ and include/. The system glibc is
# always included as the last column. MEMWHY_TRUTH_RUNS sets how many random
# runs each column makes (default 10 here, 40 in the plain truth test).
# A star after a number marks a known miss: the case is reported, not failed.
set -u

lab="${MEMWHY_GLIBC_LAB:-}"
if [ -z "$lab" ] || [ ! -d "$lab" ]; then
    echo "Set MEMWHY_GLIBC_LAB to the folder that holds the glibc-VERSION directories." >&2
    exit 2
fi

root="$(cd "$(dirname "$0")/../.." && pwd)"
export MEMWHY_TRUTH_RUNS="${MEMWHY_TRUTH_RUNS:-10}"
cd "$root" || exit 2

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

versions=()
for dir in "$lab"/glibc-*; do
    [ -d "$dir/lib" ] && versions+=("$dir")
done
if [ "${#versions[@]}" -eq 0 ]; then
    echo "No glibc-VERSION directories with a lib/ folder in $lab." >&2
    exit 2
fi
mapfile -t versions < <(printf '%s\n' "${versions[@]}" | sort -V)
versions+=("")

columns=()
status=0
for dir in "${versions[@]}"; do
    if [ -n "$dir" ]; then
        label="$(basename "$dir")"
        label="${label#glibc-}"
        echo "== glibc $label" >&2
        out="$(MEMWHY_TRUTH_GLIBC="$dir" cargo test -j2 -q -p memwhy --test truth -- "$@" 2>&1)"
    else
        label="system"
        echo "== system glibc" >&2
        out="$(env -u MEMWHY_TRUTH_GLIBC cargo test -j2 -q -p memwhy --test truth -- "$@" 2>&1)"
    fi
    rc=$?
    [ "$rc" -ne 0 ] && status=1
    printf '%s\n' "$out" | grep -E '^(PASS|FAIL|SKIP)' >&2
    printf '%s\n' "$out" | awk -F'\t' -v col="$label" '
        $1 == "ROW" { printf "%s\t%s\t%.2f%%%s\n", $3, col, $6, ($7 == 1 ? "*" : "") }' >> "$work/cells"
    printf '%s\n' "$out" | sed -n 's/^FAIL \([^:]*\):.*/\1/p' |
        awk -v col="$label" '{ printf "%s\t%s\tFAIL\n", $0, col }' >> "$work/cells"
    columns+=("$label")
done

touch "$work/cells"
awk -F'\t' -v cols="$(IFS=,; echo "${columns[*]}")" '
    BEGIN { n = split(cols, c, ",") }
    { if (!($1 in seen)) { seen[$1] = 1; order[++k] = $1 } cell[$1 SUBSEP $2] = $3 }
    END {
        w = 28
        printf "%-" w "s", "case"
        for (i = 1; i <= n; i++) printf " %9s", c[i]
        printf "\n"
        for (r = 1; r <= k; r++) {
            printf "%-" w "s", substr(order[r], 1, w)
            for (i = 1; i <= n; i++) {
                v = cell[order[r] SUBSEP c[i]]
                printf " %9s", (v == "" ? "-" : v)
            }
            printf "\n"
        }
    }' "$work/cells"
exit "$status"
