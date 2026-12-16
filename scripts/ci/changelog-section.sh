#!/bin/sh
# Prints the CHANGELOG.md section of one version, without its heading, for use
# as release notes.
#
# Usage: scripts/ci/changelog-section.sh VERSION [CHANGELOG]
#   VERSION    such as 0.1.0 (a leading v is accepted)
#   CHANGELOG  path to the file, default CHANGELOG.md
#
# Exits 1 when the version has no section or the section is empty, so a
# release cannot go out with blank notes.
set -eu

version=${1:?usage: changelog-section.sh VERSION [CHANGELOG]}
file=${2:-CHANGELOG.md}
version=${version#v}

if [ ! -f "$file" ]; then
    echo "changelog-section: $file does not exist" >&2
    exit 1
fi

notes=$(awk -v want="$version" '
    /^## \[/ {
        if (found) { exit }
        heading = $0
        sub(/^## \[/, "", heading)
        sub(/\].*$/, "", heading)
        if (heading == want) { found = 1 }
        next
    }
    # Link references at the bottom end the last section.
    found && /^\[[^]]+\]: / { exit }
    found { print }
' "$file")

# Trim blank lines at both ends.
notes=$(printf '%s\n' "$notes" | sed -e '/./,$!d' | sed -e ':a' -e '/^\n*$/{$d;N;ba' -e '}')

if [ -z "$notes" ]; then
    echo "changelog-section: no notes for version $version in $file" >&2
    exit 1
fi
printf '%s\n' "$notes"
