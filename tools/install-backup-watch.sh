#!/usr/bin/env bash
# Install the backup watcher and the switch-off it can ask for (docs/backup-watch.md). Starts
# nothing and arms nothing: that is `jkbase-backup-watch arm`. Idempotent; refuses while armed.
#
#   sudo tools/install-backup-watch.sh           install or update
#   sudo tools/install-backup-watch.sh --check   is what is here installed? Changes nothing; 1 if not
#   sudo tools/install-backup-watch.sh --uninstall   take it all away; refuses while armed too
#
# BACKUP_WATCH_ROOT is for tools/install-backup-watch.test.sh: everything goes below it.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="${BACKUP_WATCH_ROOT:-}"
NAME=jkbase-backup-watch
LIB="$ROOT/usr/local/lib/$NAME"
COMMAND="$ROOT/usr/local/sbin/$NAME"
UNIT_DIR="$ROOT/etc/systemd/system"
ETC="$ROOT/etc/$NAME"
WATCH="$ROOT/var/lib/$NAME"
OFF="$ROOT/var/lib/jkbase-backup-off"
# Below BACKUP_WATCH_ROOT everything is the caller's.
OWNER=root WATCHER="$NAME"
[ -z "$ROOT" ] || OWNER="$(id -un)" WATCHER="$(id -un)"
PROGRAMS=(common.py watch.py off.py ctl.py)
UNITS=("$NAME.service" jkbase-backup-off.path jkbase-backup-off.service)

usage() {
    echo "usage: sudo $0 [--check | --uninstall]" >&2
    exit 2
}
[ $# -le 1 ] || usage
case "${1:-}" in "" | --check | --uninstall) ;; *) usage ;; esac
[ -n "$ROOT" ] || [ "$(id -u)" = 0 ] || {
    echo "run it with sudo" >&2
    exit 1
}

wrong=0
no() {
    echo "NOT INSTALLED: $*" >&2
    wrong=1
}
# is <file> <owner> <mode>: a link has mode 777, so it never is.
is() {
    [ "$(stat -c '%U %a' "$1" 2>/dev/null)" = "$2 $3" ] || no "$1 must be $2's, mode $3"
}

check() {
    local f
    for f in "${PROGRAMS[@]}"; do
        cmp -s "$HERE/backup-watch/$f" "$LIB/$f" || no "$LIB/$f isn't this checkout's"
    done
    for f in "${UNITS[@]}"; do
        cmp -s "$HERE/units/$f" "$UNIT_DIR/$f" || no "$UNIT_DIR/$f isn't this checkout's"
    done
    [ "$(readlink "$COMMAND" 2>/dev/null)" = "/usr/local/lib/$NAME/ctl.py" ] || no "the command $COMMAND"
    is "$LIB" "$OWNER" 755
    is "$ETC" "$OWNER" 700
    is "$ETC/sites" "$OWNER" 600
    is "$OFF" "$OWNER" 755
    is "$WATCH" "$WATCHER" 700
    id "$NAME" >/dev/null 2>&1 || no "no user $NAME"
    # Not wrong, only not ready: `arm` says the same.
    [ -e "$ETC/alarm-url" ] || echo "to do before arming: the alarm's address in $ETC/alarm-url"
    [ -s "$ETC/sites" ] || echo "to do before arming: the sites to visit in $ETC/sites"
    [ "$wrong" = 0 ] || exit 1
    echo "installed; latch: $(cut -d' ' -f1 "$OFF/latch" 2>/dev/null || echo none)"
}

if [ "${1:-}" = --check ]; then
    check
    exit 0
fi

case "$(cut -d' ' -f1 "$OFF/latch" 2>/dev/null || true)" in
arming | armed | firing | restarting)
    echo "it is armed or being armed, or a switch-off is at work: run \`$NAME disarm\` first. Nothing was changed" >&2
    exit 1
    ;;
esac

if [ "${1:-}" = --uninstall ]; then
    # After a switch-off nobody disarmed, both still wait. Units that aren't there are no fault.
    systemctl disable --now jkbase-backup-off.path "$NAME.service" 2>/dev/null || true
    systemctl stop jkbase-backup-off.service 2>/dev/null || true
    # Whatever else runs as the watcher's user (a hung `sudo -u`) could write again, and keeps `userdel` from it.
    for _ in {1..50}; do
        pkill -KILL -U "$NAME" 2>/dev/null || break
        sleep 0.1
    done
    for f in "${UNITS[@]}"; do rm -f "$UNIT_DIR/$f"; done
    rm -rf "$UNIT_DIR/$NAME.service.d" "$LIB" "$WATCH"
    rm -f "$COMMAND" "$OFF/latch" "$OFF/latch.lock" "$OFF/arm.lock" "$OFF/unfinished"
    systemctl daemon-reload
    ! id "$NAME" >/dev/null 2>&1 || userdel "$NAME"
    # What a switch-off moved is the only copy of the backup setting; the rest is a person's too.
    rmdir "$OFF" 2>/dev/null || true
    for f in "$OFF" "$ETC"; do [ ! -e "$f" ] || echo "kept: $f"; done
    echo "uninstalled"
    exit 0
fi

umask 022
id "$NAME" >/dev/null 2>&1 ||
    useradd --system --no-create-home --home-dir /nonexistent --shell /usr/sbin/nologin "$NAME"
install -d -m 0755 "$LIB" "$(dirname "$COMMAND")" "$UNIT_DIR" "$OFF"
install -d -m 0700 "$ETC"
install -d -m 0700 -o "$WATCHER" -g "$(id -gn "$WATCHER")" "$WATCH"
for f in "${PROGRAMS[@]}"; do
    mode=0644
    [ "$f" != ctl.py ] || mode=0755
    install -m "$mode" "$HERE/backup-watch/$f" "$LIB/$f"
done
ln -sfn "/usr/local/lib/$NAME/ctl.py" "$COMMAND"
for f in "${UNITS[@]}"; do install -m 0644 "$HERE/units/$f" "$UNIT_DIR/$f"; done
[ -e "$ETC/sites" ] || install -m 0600 /dev/null "$ETC/sites"
systemctl daemon-reload
check
echo "Nothing is started or armed. Next: docs/backup-watch.md, \"Arm it\"."
