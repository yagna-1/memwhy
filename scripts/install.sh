#!/bin/sh
# Installs memwhy from a GitHub release.
#
#   curl -fsSL https://raw.githubusercontent.com/yagna-1/memwhy/main/scripts/install.sh | sh
#   sh install.sh --version 0.1.0 --dir /opt/tools/bin
#
# POSIX sh. It downloads a static binary, checks its SHA-256 against the
# release's SHA256SUMS, and copies it into place. It never uses sudo.
#
# Everything is a function and `main` is called on the last line, so a download
# that is cut short stops at a syntax error or runs nothing at all. The last
# line also ends with a marker argument. Without it, a cut after `main` or
# after `main "$@"` would still be a complete command, and main refuses to do
# anything until it has seen the marker.

set -eu

REPO="yagna-1/memwhy"
DEFAULT_BASE_URL="https://github.com/${REPO}/releases"

say() {
    printf 'memwhy-install: %s\n' "$*"
}

fail() {
    printf 'memwhy-install: error: %s\n' "$*" >&2
    exit 1
}

usage() {
    cat <<EOF
Install memwhy, a tool that explains where a Linux process's memory went.

Usage: install.sh [--version VERSION] [--dir DIR] [--help]

Options:
  --version VERSION  Install this release, such as 0.1.0 or v0.1.0.
                     The default is the latest release.
  --dir DIR          Install into DIR. The default is \$MEMWHY_INSTALL_DIR if
                     set, otherwise \$HOME/.local/bin. DIR is created if needed.
  -h, --help         Show this text.

Environment:
  MEMWHY_INSTALL_DIR  Same as --dir. The flag wins.
  MEMWHY_BASE_URL     Where releases are downloaded from. The default is
                      ${DEFAULT_BASE_URL}
                      Expected layout under it:
                        latest                          redirects to .../tag/vX.Y.Z
                        download/vX.Y.Z/memwhy-vX.Y.Z-ARCH-unknown-linux-musl.tar.gz
                        download/vX.Y.Z/SHA256SUMS
                      This exists for mirrors and for testing the installer; the
                      checksum is read from the same place as the archive, so
                      only point it at a server you trust.

Needs: Linux on x86_64 or aarch64, curl or wget, tar, and sha256sum.
Nothing is installed outside DIR and a temporary folder that is removed after.
EOF
}

need() {
    command -v "$1" >/dev/null 2>&1 || fail "$1 is required but was not found. Install it and run this again."
}

# Prints the architecture part of the release file name.
detect_arch() {
    os=$(uname -s)
    [ "$os" = "Linux" ] || fail "memwhy reads /proc, so it only runs on Linux; this is $os."
    machine=$(uname -m)
    case "$machine" in
        x86_64 | amd64) printf 'x86_64\n' ;;
        aarch64 | arm64) printf 'aarch64\n' ;;
        *) fail "no release for the CPU '$machine'. Releases exist for x86_64 and aarch64; build from source with cargo instead." ;;
    esac
}

# Downloads URL to the file OUT, or fails with a message that names the URL.
download() {
    url=$1
    out=$2
    case "$url" in
        https://*) proto='=https' ;;
        http://*) proto='=http,https' ;;
        *) fail "not an http(s) URL: $url" ;;
    esac
    if command -v curl >/dev/null 2>&1; then
        curl --fail --silent --show-error --location --proto "$proto" --proto-redir "$proto" \
            --retry 3 --output "$out" "$url" \
            || fail "could not download $url"
    elif command -v wget >/dev/null 2>&1; then
        wget --quiet --output-document="$out" "$url" \
            || fail "could not download $url"
    else
        fail "curl or wget is required but neither was found."
    fi
}

# Prints the URL that URL redirects to, for resolving ".../releases/latest".
final_url() {
    url=$1
    if command -v curl >/dev/null 2>&1; then
        curl --fail --silent --show-error --location --head --output /dev/null \
            --write-out '%{url_effective}' "$url" \
            || fail "could not look up the latest release at $url"
    else
        # wget has no "print the final URL" switch; the Location header of the
        # one redirect GitHub answers with is enough.
        location=$(wget --quiet --server-response --spider --max-redirect=0 "$url" 2>&1 \
            | sed -n 's/^ *[Ll]ocation: *//p' | head -n 1 | tr -d '\r')
        [ -n "$location" ] || fail "could not look up the latest release at $url"
        printf '%s\n' "$location"
    fi
}

# Prints the SHA-256 of a file.
sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | cut -d ' ' -f 1
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | cut -d ' ' -f 1
    else
        fail "sha256sum is required but was not found."
    fi
}

# A version is digits and dots with an optional pre-release part. Nothing else
# may reach a URL or a file name.
validate_version() {
    case "$1" in
        '' | *[!0-9A-Za-z.+-]*) fail "'$1' is not a version. Use something like 0.1.0." ;;
    esac
    case "$1" in
        [0-9]*.[0-9]*.[0-9]*) ;;
        *) fail "'$1' is not a version. Use something like 0.1.0." ;;
    esac
}

resolve_latest() {
    base=$1
    resolved=$(final_url "${base}/latest")
    tag=${resolved##*/}
    case "$tag" in
        v[0-9]*) printf '%s\n' "${tag#v}" ;;
        *) fail "the latest release at ${base}/latest has an unexpected name '$tag'. Use --version." ;;
    esac
}

main() {
    version=""
    dir=""
    complete=""
    while [ "$#" -gt 0 ]; do
        case "$1" in
            -h | --help)
                usage
                exit 0
                ;;
            --version)
                [ "$#" -ge 2 ] || fail "--version needs a value, such as --version 0.1.0."
                version=$2
                shift 2
                ;;
            --version=*)
                version=${1#--version=}
                shift
                ;;
            --dir)
                [ "$#" -ge 2 ] || fail "--dir needs a value, such as --dir \$HOME/bin."
                dir=$2
                shift 2
                ;;
            --dir=*)
                dir=${1#--dir=}
                shift
                ;;
            --end-of-script)
                complete=yes
                shift
                ;;
            *)
                usage >&2
                fail "unknown option '$1'."
                ;;
        esac
    done
    [ "$complete" = yes ] || fail "this script was cut short while downloading. Nothing was done. Run the download again."

    version=${version#v}
    if [ -n "$version" ]; then
        validate_version "$version"
    fi

    if [ -z "$dir" ]; then
        dir=${MEMWHY_INSTALL_DIR:-}
    fi
    if [ -z "$dir" ]; then
        [ -n "${HOME:-}" ] || fail "HOME is not set. Pass --dir."
        dir="$HOME/.local/bin"
    fi

    base=${MEMWHY_BASE_URL:-$DEFAULT_BASE_URL}
    base=${base%/}

    need uname
    need tar
    need mktemp
    arch=$(detect_arch)
    target="${arch}-unknown-linux-musl"

    if [ -z "$version" ]; then
        say "looking up the latest release"
        version=$(resolve_latest "$base")
        validate_version "$version"
    fi
    tag="v${version}"
    archive="memwhy-${tag}-${target}.tar.gz"

    tmp=$(mktemp -d "${TMPDIR:-/tmp}/memwhy-install.XXXXXX") || fail "cannot create a temporary folder."
    # shellcheck disable=SC2064 # the path is fixed now, on purpose
    trap "rm -rf '$tmp'" EXIT HUP INT TERM

    say "downloading memwhy ${version} for ${target}"
    download "${base}/download/${tag}/${archive}" "$tmp/$archive"
    download "${base}/download/${tag}/SHA256SUMS" "$tmp/SHA256SUMS"

    # The line is "HASH  FILE" (a "*" before FILE marks binary mode).
    expected=$(awk -v f="$archive" '{ n = $2; sub(/^\*/, "", n); if (n == f) { print $1; exit } }' "$tmp/SHA256SUMS")
    [ -n "$expected" ] || fail "SHA256SUMS has no entry for $archive. Nothing was installed."
    actual=$(sha256_of "$tmp/$archive")
    if [ "$expected" != "$actual" ]; then
        fail "checksum mismatch for $archive: expected $expected, got $actual. Nothing was installed."
    fi
    say "checksum ok ($actual)"

    mkdir "$tmp/unpack"
    tar -xzf "$tmp/$archive" -C "$tmp/unpack" || fail "could not unpack $archive."
    binary="$tmp/unpack/memwhy-${tag}-${target}/memwhy"
    [ -f "$binary" ] || fail "$archive does not contain memwhy-${tag}-${target}/memwhy."

    if ! mkdir -p "$dir" 2>/dev/null; then
        fail "cannot create $dir. Choose a folder you can write to with --dir; this script never uses sudo."
    fi
    [ -w "$dir" ] || fail "$dir is not writable. Choose a folder you can write to with --dir; this script never uses sudo."

    # Copy next to the final name, then rename, so a running memwhy is never
    # half replaced and a failed copy leaves the old file alone.
    staged="$dir/.memwhy.install.$$"
    cp "$binary" "$staged" || fail "could not write into $dir."
    chmod 755 "$staged"
    mv -f "$staged" "$dir/memwhy" || fail "could not move memwhy into $dir."

    installed=$("$dir/memwhy" --version) \
        || fail "memwhy was copied to $dir/memwhy but does not run on this system."
    say "installed $installed to $dir/memwhy"

    case ":${PATH:-}:" in
        *":$dir:"*) ;;
        *) say "$dir is not on your PATH. Add it, or run $dir/memwhy directly." ;;
    esac
    say "memwhy reads other processes' memory; usually it must run as root: sudo $dir/memwhy PID"
}

main "$@" --end-of-script
