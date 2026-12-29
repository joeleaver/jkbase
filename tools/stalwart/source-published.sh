#!/usr/bin/env bash
# Whether anyone can get the source of one version of the mail server: asks as a stranger does,
# without a login, for its tag and its whole archive, and compares the archive's SHA-256.
#
#   tools/stalwart/source-published.sh <commit> <version> <archive-sha256>
#
# ship-stalwart-layer.sh runs it before a layer goes to a server (docs/mail-layer.md).
set -euo pipefail

[ $# = 3 ] || { sed -n '2,7p' "$0" | sed 's/^# \{0,1\}//' >&2; exit 1; }
source "$(dirname "$0")/source-names.sh"
source_names "$1" "$2"
[[ "$3" =~ ^[0-9a-f]{64}$ ]] || { echo "source-published: no SHA-256: $3" >&2; exit 1; }

# -q: no .curlrc, which could hold a login.
get() { curl -q -fsSL --proto '=https' --proto-redir '=https' --retry 3 --max-time 600 "$@"; }
get -o /dev/null "$SOURCE_URL/tree/$TAG" ||
    { echo "source-published: $SOURCE_URL has no version $TAG: run tools/stalwart/publish-source.sh" >&2; exit 1; }
# To a file: a retry begins it anew, and in a pipe would add to what came before.
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
get -o "$WORK/archive" "$SOURCE_URL/releases/download/$TAG/$ASSET" ||
    { echo "source-published: $TAG has no archive $ASSET" >&2; exit 1; }
got="$(sha256sum "$WORK/archive" | cut -d' ' -f1)"
[ "$got" = "$3" ] ||
    { echo "source-published: the archive of $TAG is another one: sha256 $got, not $3" >&2; exit 1; }
echo "source-published: $SOURCE_URL/releases/tag/$TAG"
