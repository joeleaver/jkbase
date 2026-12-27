#!/usr/bin/env bash
# Under the check VM's unit, can a program install a seccomp filter of its own? Firecracker does in
# each of its threads and panics if it can't. What `@system-service` lets through differs by systemd
# version, so CI runs this on 255 too. Needs systemd and root; `--user` tries it without.
set -euo pipefail
unit="$(cd "$(dirname "$0")" && pwd)/units/jkbase-keeper-check@.service"
as=(--uid=nobody)
[ "${1:-}" != --user ] || as=(--user)

# An allow-everything filter, installed the way Firecracker 1.15 does it: seccomp(2), not prctl(2).
probe='
import ctypes, os, struct, sys
libc = ctypes.CDLL(None, use_errno=True)
allow = ctypes.create_string_buffer(struct.pack("HBBI", 6, 0, 0, 0x7fff0000))
prog = ctypes.create_string_buffer(struct.pack("HxxxxxxP", 1, ctypes.addressof(allow)))
assert libc.prctl(38, 1, 0, 0, 0) == 0
nr = {"x86_64": 317, "aarch64": 277}[os.uname().machine]
if libc.syscall(nr, 1, 0, prog) != 0:
    sys.exit("seccomp(2): " + os.strerror(ctypes.get_errno()))
'
# try <the unit's SystemCall… lines>
try() {
    local props=() line
    while read -r line; do props+=(-p "$line"); done <<<"$1"
    systemd-run "${as[@]}" --quiet --wait --pipe --collect -p NoNewPrivileges=yes "${props[@]}" \
        /usr/bin/python3 -c "$probe"
}

lines=$(grep '^SystemCall' "$unit")
grep -q '^SystemCallFilter=@system-service' <<<"$lines" || { echo "FAIL: no filter in $unit"; exit 1; }
try "$lines" || { echo "FAIL: the unit keeps Firecracker from installing its filters"; exit 1; }

# The probe must be able to fail: 255 refuses the call unless the unit names it.
version=$(systemctl --version | awk 'NR==1 {print $2}')
if [ "$version" = 255 ] && try "${lines/@system-service seccomp/@system-service}" 2>/dev/null; then
    echo "FAIL: the probe passes without seccomp in the filter, so it proves nothing"
    exit 1
fi
echo "ok: seccomp(2) works under the check VM's unit (systemd $version)"
