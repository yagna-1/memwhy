#!/bin/sh
# Runs inside a container of the distro matrix. It installs what the truth
# programs need, then checks a prebuilt static memwhy and the prebuilt truth
# harness against this distro's own C library.
#
# Usage: scripts/ci/distro-test.sh DIR MODE
#   DIR   holds `memwhy` (the static release binary) and `truth` (the harness)
#   MODE  `truth`  run the truth harness, which builds tests/truth/alloc_truth.c
#                  with this distro's gcc and glibc
#         `smoke`  only the smoke check; for musl, because alloc_truth.c uses
#                  glibc's malloc_trim and cannot be built there
#
# The container needs the SYS_PTRACE capability: the harness starts memwhy
# next to the target, not above it, and Yama only lets a tracer read an
# unrelated process with that capability.
set -eu

dir=${1:?usage: distro-test.sh DIR MODE}
mode=${2:?usage: distro-test.sh DIR MODE}
here=$(cd "$(dirname "$0")" && pwd)

# shellcheck source=/dev/null
. /etc/os-release
echo "== $PRETTY_NAME, $(uname -m)"

# The harness runs the external `kill` command, which minimal images lack.
have_everything() {
    command -v jq >/dev/null 2>&1 || return 1
    { [ -x /bin/kill ] || [ -x /usr/bin/kill ]; } || return 1
    [ "$mode" = smoke ] || command -v gcc >/dev/null 2>&1
}

# Debian 11 is past its support, and its mirrors no longer serve the files
# the package index lists (debian-security answers 404). archive.debian.org
# keeps the whole release; its Release files have expired, so the date check
# is switched off for this release only.
use_debian_archive() {
    if [ "${ID:-}" = debian ] && [ "${VERSION_ID:-}" = 11 ]; then
        echo "deb http://archive.debian.org/debian bullseye main" >/etc/apt/sources.list
        echo "deb http://archive.debian.org/debian-security bullseye-security main" >>/etc/apt/sources.list
        rm -f /etc/apt/sources.list.d/*
        echo 'Acquire::Check-Valid-Until "false";' >/etc/apt/apt.conf.d/99archive
    fi
}

install_packages() {
    if have_everything; then
        return
    fi
    if command -v apt-get >/dev/null 2>&1; then
        use_debian_archive
        apt-get update -qq
        DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
            gcc libc6-dev procps jq >/dev/null
    elif command -v dnf >/dev/null 2>&1; then
        dnf install -y -q gcc procps-ng jq >/dev/null
    elif command -v apk >/dev/null 2>&1; then
        apk add --no-cache jq procps-ng >/dev/null
    else
        echo "distro-test.sh: no known package manager" >&2
        exit 2
    fi
}

install_packages
echo "== C library: $(ldd --version 2>&1 | head -n 1)"

"$dir/memwhy" --version
"$here/smoke.sh" "$dir/memwhy"

case "$mode" in
smoke)
    echo "== truth harness not run here: alloc_truth.c needs glibc"
    ;;
truth)
    log=$(mktemp)
    # A POSIX shell has no pipefail, so the harness writes its own exit status
    # to a file while its output goes to the log and the console.
    { rc=0; MEMWHY_BIN="$dir/memwhy" "$dir/truth" 2>&1 || rc=$?; echo "$rc" >"$log.status"; } | tee "$log"
    status=$(cat "$log.status")
    # The harness prints SKIP and exits 0 when it cannot read the target or
    # cannot find gcc. In CI that must count as a failure, not a pass.
    if grep -q '^SKIP' "$log"; then
        echo "distro-test: the truth harness skipped itself, which is a failure here" >&2
        exit 1
    fi
    if ! grep -q '^PASS' "$log"; then
        echo "distro-test: the truth harness reported no passing case" >&2
        exit 1
    fi
    exit "$status"
    ;;
*)
    echo "distro-test.sh: unknown mode $mode" >&2
    exit 2
    ;;
esac
