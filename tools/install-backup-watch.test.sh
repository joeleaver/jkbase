#!/usr/bin/env bash
# Tests of tools/install-backup-watch.sh, below a temporary directory with stand-ins for `useradd`
# and `systemctl`: what it puts there, that it starts and arms nothing, and what --check sees. Then
# systemd's own look at the units. As an ordinary user.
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
expect() { # <what> <exit code> <in its output> [args]
    local what="$1" want="$2" text="$3" rc=0
    shift 3
    PATH="$T/bin:$PATH" BACKUP_WATCH_ROOT="$T/root" "$HERE/install-backup-watch.sh" "$@" >"$T/said" 2>&1 || rc=$?
    if [ "$rc" = "$want" ] && grep -q -- "$text" "$T/said"; then ok "$what"; else bad "$what (exit $rc)"; fi
}

mkdir "$T/bin" "$T/root"
for tool in useradd userdel systemctl; do
    printf '#!/bin/sh\necho "%s $*" >>"%s/calls"\n' "$tool" "$T" >"$T/bin/$tool"
done
# `id` knows the watcher's user once it was made.
cat >"$T/bin/id" <<FAKE
#!/bin/sh
case "\$*" in *jkbase-backup-watch*) grep -qs useradd "$T/calls" ;; *) exec $(command -v id) "\$@" ;; esac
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

for state in armed firing restarting; do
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
expect "the uninstall" 0 "^kept: $OFF" --uninstall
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
