#!/usr/bin/env bash
# Publish the source of one version of the mail server: one commit and one tag in the public
# repository, and a release with the whole archive. Read docs/mail-layer.md, "Publish the source",
# first: the operator says yes to each version.
#
#   tools/stalwart/publish-source.sh [--dry-run] <archive> <build.json>
#
# <build.json> is what build.sh made of this very archive: nothing is published that wasn't built.
# $JKBASE_PRIVATE_WORDS names the operator's list of names that must not get out, one a line
# (default ~/.config/jkbase/private-words). Needs gh, logged in, and gitleaks.
#
# Never changes a version that is there. Run again after an interruption, it finishes the same one.
# --dry-run does all that needs no login and leaves the tree in the new folder $KEEP, if that is set.
set -euo pipefail

usage() { sed -n '2,15p' "$0" | sed 's/^# \{0,1\}//' >&2; exit 1; }
die() { echo "publish-source: $*" >&2; exit 1; }
DRY_RUN=0
[ "${1:-}" != --dry-run ] || { DRY_RUN=1; shift; }
[ $# = 2 ] || usage
HERE="$(cd "$(dirname "$0")" && pwd)"
source "$HERE/source-names.sh"
GIVEN="$(realpath "$1")" BUILD="$(realpath "$2")"
WORDS="${JKBASE_PRIVATE_WORDS:-$HOME/.config/jkbase/private-words}"
[ -f "$WORDS" ] || die "no list of private names at $WORDS"
for tool in gitleaks rsync zstd git gh; do command -v "$tool" >/dev/null || die "$tool not found"; done

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
# What is checked is what is uploaded, whatever becomes of the file meanwhile.
ARCHIVE="$WORK/archive"
cp "$GIVEN" "$ARCHIVE"
SHA="$(sha256sum "$ARCHIVE" | cut -d' ' -f1)"
facts="$(python3 -I - "$BUILD" "$SHA" <<'PY'
import json, sys
b = json.load(open(sys.argv[1]))
if b["source_sha256"] != sys.argv[2]:
    sys.exit("publish-source: build.json is about another archive: nothing shows that this one builds")
print(b["commit"], b["version"])
PY
)"
read -r COMMIT VERSION <<<"$facts"
source_names "$COMMIT" "$VERSION"
[ "$(basename "$GIVEN")" = "$ASSET" ] || die "$GIVEN isn't called $ASSET"

mkdir "$WORK/in"
zstd -dcq "$ARCHIVE" >"$WORK/source.tar"
# Who packed it is in every entry.
tar tvf "$WORK/source.tar" --numeric-owner | awk '$2 != "0/0" { print; exit 1 }' ||
    die "the archive names a user"
tar xf "$WORK/source.tar" -C "$WORK/in"
rm "$WORK/source.tar"
SRC="$WORK/in/${ASSET%.tar.zst}"
[ "$(ls -A "$WORK/in")" = "$(basename "$SRC")" ] || die "more in the archive than its folder"
grep -qF "$COMMIT" "$SRC/README.md" || die "the README is about another commit"
python3 -I "$HERE/source_check.py" "$SRC" "$WORDS"

# The repository has all but the libraries, which cargo downloads there.
rm -rf "$SRC/vendor"
grep -qx '# The libraries in vendor/:' "$SRC/.cargo/config.toml" || die "no mark in .cargo/config.toml"
sed -i '/^# The libraries in vendor\/:$/,$d' "$SRC/.cargo/config.toml"

# A git of its own: no settings, hooks or ignore rules of this machine or of the source, and the
# address GitHub gives out in place of a real one. Nor does the time zone go out.
export TZ=UTC
# shellcheck disable=SC2046 # names, one a line
unset $(git rev-parse --local-env-vars)
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null GIT_TERMINAL_PROMPT=0
export GIT_AUTHOR_NAME=jkbase GIT_COMMITTER_NAME=jkbase
export GIT_AUTHOR_EMAIL=noreply@github.com GIT_COMMITTER_EMAIL=noreply@github.com
REPO="$WORK/repo"
git init -q -b main "$REPO"
# Byte for byte, whatever a .gitattributes in the source says.
echo '* -text !eol !ident !filter !working-tree-encoding' >"$REPO/.git/info/attributes"
g() { git -C "$REPO" -c core.hooksPath=/dev/null -c core.autocrlf=false -c gc.auto=0 "$@"; }
tree_of() {
    git -C "$SRC" --git-dir="$REPO/.git" --work-tree="$SRC" -c core.autocrlf=false add -Af . &&
        g write-tree
}

TREE="$(tree_of)"

if [ "$DRY_RUN" = 1 ]; then
    echo "publish-source: --dry-run: $TAG would be tree $TREE, archive sha256 $SHA"
    if [ -n "${KEEP:-}" ]; then mkdir "$KEEP" && cp -a "$SRC/." "$KEEP/"; fi
    exit 0
fi

[ "$(gh repo view "$SOURCE_REPO" --json visibility --jq .visibility)" = PUBLIC ] ||
    die "$SOURCE_REPO isn't there or isn't public"
g remote add origin "$SOURCE_URL.git"
g config credential.helper '!gh auth git-credential'
there="$(g ls-remote origin "refs/tags/$TAG" refs/heads/main)"
if grep -q "refs/tags/$TAG\$" <<<"$there"; then
    g fetch -q --depth 1 origin "refs/tags/$TAG:refs/tags/$TAG"
    [ "$(g rev-parse "$TAG^{tree}")" = "$TREE" ] || die "$TAG is there already, with other contents"
    echo "publish-source: $TAG is there already, the same"
else
    parent=()
    if grep -q 'refs/heads/main$' <<<"$there"; then
        g fetch -q --depth 1 origin main
        parent=(-p "$(g rev-parse FETCH_HEAD)")
    fi
    new="$(g commit-tree "$TREE" "${parent[@]}" -m "Source of $TAG")"
    g tag "$TAG" "$new"
    # Both or neither; no force, so nothing that is there can be replaced.
    g push -q --atomic origin "$new:refs/heads/main" "refs/tags/$TAG"
fi

# Finishing an older version doesn't make it the newest.
latest=false
[ "$(g ls-remote origin refs/heads/main | cut -f1)" != "$(g rev-parse "$TAG^{commit}")" ] || latest=true
# A draft until its files are up: nobody ever sees a release without its archive.
state="$(gh release view "$TAG" -R "$SOURCE_REPO" --json isDraft --jq .isDraft 2>/dev/null || true)"
if [ "$state" != false ]; then
    cp "$ARCHIVE" "$WORK/$ASSET"
    echo "$SHA  $ASSET" >"$WORK/$ASSET.sha256"
    cat >"$WORK/notes.md" <<MD
The source of the jkbase mail server, a modified Stalwart $VERSION, commit \`$COMMIT\` of our copy.

\`$ASSET\` is complete: the source of every library is in it, and it builds without a network (BUILD.md). GitHub's own "Source code" files lack the libraries.

SHA-256: \`$SHA\`
MD
    [ "$state" = true ] || gh release create "$TAG" -R "$SOURCE_REPO" --draft --verify-tag \
        --title "$TAG" --notes-file "$WORK/notes.md"
    gh release upload "$TAG" -R "$SOURCE_REPO" --clobber "$WORK/$ASSET" "$WORK/$ASSET.sha256"
    gh release edit "$TAG" -R "$SOURCE_REPO" --draft=false --latest="$latest"
fi
"$HERE/source-published.sh" "$COMMIT" "$VERSION" "$SHA"
