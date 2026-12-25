#!/usr/bin/env bash
# Tests of tools/install-backup-watch.sh, below a temporary directory with stand-ins for `useradd`
# and `systemctl`: what it puts there, that it starts and arms nothing, and what --check sees. Then
# systemd's own look at the units. As an ordinary user.
#
# With --systemd: installed for real and armed over a made-up server, so that the watcher reads the
# real journal in its real sandbox. For a throwaway machine (CI) only:
#   sudo tools/install-backup-watch.test.sh --systemd
set -uo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
T="$(mktemp -d "${TMPDIR:-/var/tmp}/backup-watch.XXXXXX")"
trap 'rm -rf "$T"' EXIT
fails=0
ok() { echo "ok   $1"; }
bad() {
    echo "FAIL $1: $(cat "$T/said")" >&2
    fails=$((fails + 1))
}

if [ "${1:-}" = --systemd ]; then
    NAME=jkbase-backup-watch
    UNIT=/etc/systemd/system/jkbase.service
    [ "$(id -u)" = 0 ] || { echo "run it with sudo" >&2; exit 1; }
    # A machine that has any of these is no throwaway one.
    if [ -e "$UNIT" ] || [ -e "$UNIT.d" ] || [ -e /usr/local/bin/jkbase-server ] || id "$NAME" >/dev/null 2>&1; then
        echo "there is a jkbase here already: not on this machine" >&2
        exit 1
    fi
    # shellcheck disable=SC2329 # the trap's
    away() {
        "$NAME" disarm
        "$HERE/install-backup-watch.sh" --uninstall
        systemctl stop jkbase
        rm -rf "$UNIT" "$UNIT.d" "/etc/${NAME:?}" /usr/local/bin/jkbase-server "$T"
        systemctl daemon-reload
    } >/dev/null 2>&1
    trap away EXIT
    # By this name and as root, or its lines aren't the server's. One sign of life, and an API.
    cp -L /usr/bin/python3 /usr/local/bin/jkbase-server
    cat >"$T/server.py" <<'SERVER'
import http.server
print("\x1b[2m2026-01-01T00:00:00.123456Z\x1b[0m \x1b[32m INFO\x1b[0m \x1b[2mjkbase_server::log_lines\x1b[0m"
      "\x1b[2m:\x1b[0m still logging", flush=True)
class Api(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()
http.server.HTTPServer(("127.0.0.1", 9090), Api).serve_forever()
SERVER
    printf '[Service]\nEnvironment=PYTHONHOME=/usr\nExecStart=/usr/local/bin/jkbase-server %s\n' "$T/server.py" >"$UNIT"
    mkdir "$UNIT.d"
    printf '[Service]\nEnvironment=JKBASE_BACKUP_CONFIG=/x\n' >"$UNIT.d/95-backups.conf"
    systemctl daemon-reload && systemctl start jkbase
    for _ in {1..50}; do curl -sf http://127.0.0.1:9090/health && break; sleep 0.2; done
    "$HERE/install-backup-watch.sh" >"$T/said" 2>&1 || bad "the install"
    install -m 0600 /dev/null "/etc/$NAME/alarm-url"
    echo "https://127.0.0.1/none" >"/etc/$NAME/alarm-url"
    echo '{"wakes": 1, "wake": 1, "slow": 0, "failed": 0, "forced": 0, "hours": 1}' >"$T/base"
    install -m 0600 -o "$NAME" -g "$NAME" "$T/base" "/var/lib/$NAME/base.json"
    systemctl --version | head -1
    if "$NAME" arm >"$T/said" 2>&1; then ok "armed: the journal gets to the watcher in its sandbox"; else
        journalctl -u "$NAME" -n 20 --no-pager >>"$T/said"
        bad "arm"
    fi
    "$NAME" disarm >"$T/said" 2>&1 || bad "disarm"
    setsid setpriv --reuid "$NAME" --regid "$NAME" --clear-groups sleep 600 &
    for _ in {1..50}; do pgrep -U "$NAME" >/dev/null && break; sleep 0.1; done
    if "$HERE/install-backup-watch.sh" --uninstall >"$T/said" 2>&1 && ! id "$NAME" >/dev/null 2>&1; then
        ok "one uninstall is enough with a process of its user left"
    else bad "the uninstall"; fi
    [ "$fails" = 0 ] || exit 1
    exit 0
fi

expect() { # <what> <exit code> <in its output> [args]
    local what="$1" want="$2" text="$3" rc=0
    shift 3
    PATH="$T/bin:$PATH" BACKUP_WATCH_ROOT="$T/root" "$HERE/install-backup-watch.sh" "$@" >"$T/said" 2>&1 || rc=$?
    if [ "$rc" = "$want" ] && grep -q -- "$text" "$T/said"; then ok "$what"; else bad "$what (exit $rc)"; fi
}

mkdir "$T/bin" "$T/root"
for tool in useradd systemctl; do
    printf '#!/bin/sh\necho "%s $*" >>"%s/calls"\n' "$tool" "$T" >"$T/bin/$tool"
done
# `id` knows the watcher's user once it was made.
cat >"$T/bin/id" <<FAKE
#!/bin/sh
case "\$*" in *jkbase-backup-watch*) grep -qs useradd "$T/calls" ;; *) exec $(command -v id) "\$@" ;; esac
FAKE
# The user stays while a process of it runs, as the real `userdel` has it.
cat >"$T/bin/userdel" <<FAKE
#!/bin/sh
[ ! -e "$T/alive" ] || exit 8
echo "userdel \$*" >>"$T/calls"
FAKE
cat >"$T/bin/pkill" <<FAKE
#!/bin/sh
[ "\$*" = "-KILL -U jkbase-backup-watch" ] && rm "$T/alive" 2>/dev/null
FAKE
chmod 0755 "$T/bin/"*
R="$T/root"
OFF="$R/var/lib/jkbase-backup-off"

expect "--check before the install" 1 "NOT INSTALLED" --check
if [ -z "$(ls -A "$R")" ]; then ok "--check changes nothing"; else bad "--check changed something"; fi
expect "an unknown argument" 2 "usage" --arm
expect "the install" 0 "Nothing is started or armed"
if [ "$(grep -v '^useradd ' "$T/calls")" = "systemctl daemon-reload" ]; then ok "it starts nothing"; else
    cp "$T/calls" "$T/said"
    bad "it did more than reload"
fi
if [ ! -e "$OFF/latch" ]; then ok "it arms nothing"; else bad "it armed"; fi
expect "--check after it" 0 "^installed; latch: none" --check
echo "a.example" >"$R/etc/jkbase-backup-watch/sites"
echo "disarmed 1 - -" >"$OFF/latch"
expect "again" 0 "Nothing is started or armed"
if [ "$(cat "$R/etc/jkbase-backup-watch/sites")" = a.example ]; then ok "the settings stay"; else bad "the settings went"; fi
if [ "$(grep -c useradd "$T/calls")" = 1 ]; then ok "one user"; else bad "a second useradd"; fi

for state in arming armed firing restarting; do
    echo "$state 1 - -" >"$OFF/latch"
    echo "# old" >>"$R/usr/local/lib/jkbase-backup-watch/off.py"
    expect "not while $state" 1 "disarm"
    expect "nor away while $state" 1 "disarm" --uninstall
    if [ -e "$R/etc/systemd/system/jkbase-backup-off.path" ] && [ -e "$OFF/latch" ]; then ok "all still there"; else
        bad "something went while $state"
    fi
    expect "--check sees another program" 1 "off.py isn't this checkout's" --check
done
echo "disarmed 1 - -" >"$OFF/latch"
expect "an update" 0 "installed; latch: disarmed"
chmod 0755 "$R/etc/jkbase-backup-watch"
expect "--check sees settings others can list" 1 "mode 700" --check

echo "done 1 api -" >"$OFF/latch"
echo "the setting" >"$OFF/95-backups.conf.1"
mkdir "$R/etc/systemd/system/jkbase-backup-watch.service.d"
: >"$T/calls"
echo "useradd" >"$T/calls"
touch "$T/alive"
expect "the uninstall, with a process of the watcher's user left" 0 "^kept: $OFF" --uninstall
(cd "$R" && find . -type f -o -type l) | sort >"$T/said"
if [ "$(tr '\n' ' ' <"$T/said")" = "./etc/jkbase-backup-watch/sites ./var/lib/jkbase-backup-off/95-backups.conf.1 " ]; then
    ok "a person's files stay, and nothing else"
else bad "what is left"; fi
cp "$T/calls" "$T/said"
if grep -q "^systemctl disable --now jkbase-backup-off.path jkbase-backup-watch.service" "$T/calls" &&
    grep -q "^systemctl stop jkbase-backup-off.service" "$T/calls" && grep -q "^userdel jkbase-backup-watch" "$T/calls"; then
    ok "units stopped, user gone"
else bad "the uninstall's calls"; fi
expect "--check after it" 1 "NOT INSTALLED" --check

# On any systemd: known settings, and programs that are there.
if command -v systemd-analyze >/dev/null; then
    for u in jkbase-backup-watch.service jkbase-backup-off.path jkbase-backup-off.service; do
        systemd-analyze verify "$HERE/units/$u" >"$T/said" 2>&1
        # Only what it says of ours: a machine's other units have faults of their own.
        if grep -F "units/jkbase-backup-" "$T/said" >"$T/ours"; then bad "systemd on $u"; else ok "systemd on $u"; fi
    done
fi
[ "$fails" = 0 ] || exit 1
