# Sourced. Where the mail server's source is published, and what one version is called there.
# shellcheck shell=bash disable=SC2034
SOURCE_REPO="joeleaver/jkbase-mail-server"
SOURCE_URL="https://github.com/$SOURCE_REPO"

# source_names <commit> <version>: sets TAG and ASSET, or says what is wrong.
source_names() {
    [[ "$1" =~ ^[0-9a-f]{40}$ ]] || { echo "no full commit: $1" >&2; return 1; }
    [[ "$2" =~ ^[0-9]+(\.[0-9]+){2}$ ]] || { echo "no version: $2" >&2; return 1; }
    TAG="v$2-${1:0:12}"
    ASSET="stalwart-source-$1.tar.zst"
}
