#!/bin/sh
# Print the body of the GitHub Release of a tag: the section of that tag in CHANGELOG.md
# (in Japanese), then .github/release-notes.md (packages, installation, license).
#
# Usage: sh .github/release-body.sh v<X.Y.Z>
#
# Fails, printing nothing on stdout, when CHANGELOG.md has no section "## v<X.Y.Z>" or the
# section is empty. The same file is kept in every published repository of Sekka.
set -eu

tag=${1:?usage: sh .github/release-body.sh v<X.Y.Z>}
root=$(cd "$(dirname "$0")/.." && pwd)

# $(...) drops the blank lines at the end; sed drops the ones at the start.
changes=$(awk -v head="## $tag" '
  $0 == head { found = 1; next }
  /^## / { found = 0 }
  found { print }
' "$root/CHANGELOG.md" | sed '/./,$!d')

if [ -z "$changes" ]; then
  echo "CHANGELOG.md has no changes under \"## $tag\"" >&2
  exit 1
fi

printf '## 変更点\n\n%s\n\n---\n\n' "$changes"
cat "$root/.github/release-notes.md"
