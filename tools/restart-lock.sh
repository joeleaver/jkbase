# shellcheck shell=bash
# Sourced, not run: the lock that keeps a deploy and the backups' switch-off (docs/backup-watch.md)
# apart. Both restart the server. A switch-off between a deploy's build and its restart would start
# a build nobody has judged; one during the restart would cut the takeover of the VMs short.
#
# Held from before the build until the API answers. Root's alone, or anyone who can open it could
# hold up every deploy: so a root process holds it, for as long as this shell keeps its pipe open.
# However the shell ends, the pipe closes and the lock is free.

jkbase_restart_lock() {
    # Longer than a switch-off takes at most: 5 min for a restart without the lock, 5 for builds, 3
    # for systemd to reload, 7 for the restart, 10 for the API.
    local file="${JKBASE_RESTART_LOCK:-/run/jkbase-restart.lock}" wait="${JKBASE_RESTART_LOCK_WAIT:-2100}" held=
    coproc JKBASE_LOCK {
        # shellcheck disable=SC2016 # for the inner shell
        exec sudo sh -c 'umask 077; exec flock -w "$1" "$2" sh -c "echo held; exec cat"' _ "$wait" "$file"
    }
    # The array is gone as soon as the process is, so each may be empty.
    JKBASE_LOCK_IN="${JKBASE_LOCK[1]:-}"
    { read -r held <&"${JKBASE_LOCK[0]:-}"; } 2>/dev/null || true
    if [ "$held" != held ]; then
        echo "ERROR: the backups' switch-off is at work, or $file can't be had: nothing was changed" >&2
        return 1
    fi
}

jkbase_restart_unlock() {
    [ -n "${JKBASE_LOCK_IN:-}" ] || return 0
    exec {JKBASE_LOCK_IN}>&-
    JKBASE_LOCK_IN=
}
