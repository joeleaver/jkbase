# Sourced by deploy-server.sh and provision.sh, after their pull and before they build: would the
# machine's own check (docs/start-check.md) let the server build that is at the service's path start?
#
# `cargo build` puts the new build there while the old server still runs, so a refused one is
# replaced at once by the last that started; or the running server couldn't come back from its next
# crash. The check itself is the installed one, never the repo's: a rollback mustn't bring back an
# older check.

judge_server_build() {
    local check=/usr/local/sbin/jkbase-start-check
    if [ ! -x "$check" ]; then
        echo "WARNING: no check before each start here; see docs/start-check.md"
        return 0
    fi
    sudo "$check" judge server && { trap - EXIT; return 0; }
    sudo "$check" restore server ||
        echo "ERROR: the refused build is still in place; install a newer one NOW"
    echo "ERROR: stopped, nothing was restarted"
    return 1
} >&2

# However the script ends once the build has begun (a crate that fails after the server is linked, a
# dropped connection), a build nobody judged doesn't stay. Judged first and said after: writing to
# a connection that is gone may end the script.
# A signal ends the script too, once the command that runs has: bash waits for it.
trap 'exit 143' HUP INT TERM
# shellcheck disable=SC2154 # assigned in the trap itself
trap 'said="$(judge_server_build 2>&1)" || true; echo "$said" >&2' EXIT
