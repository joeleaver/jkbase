#!/bin/bash
# Runs its arguments, each a command line, at the same time: `tools/ci/together.sh "a.sh" "sudo b.sh --x"`.
# Prints each one's output whole, in the order given, with its time. Fails, after all have ended, if any did.
# Only for commands that share no file, port, unit or user.
set -uo pipefail
[ $# -gt 0 ] || { echo "usage: $0 <command>..." >&2; exit 2; }
d="$(mktemp -d)"
trap 'rm -rf "$d"' EXIT
pids=()
for command in "$@"; do
    i=${#pids[@]}
    { SECONDS=0; rc=0; bash -c "$command" || rc=$?; echo "$SECONDS" >"$d/$i.time"; exit "$rc"; } </dev/null >"$d/$i" 2>&1 &
    pids+=($!)
done
failed=0
for i in "${!pids[@]}"; do
    rc=0
    wait "${pids[$i]}" || rc=$?
    command="${*:i+1:1}"
    echo "=== $command: exit $rc after $(cat "$d/$i.time" 2>/dev/null) s"
    cat "$d/$i"
    [ "$rc" = 0 ] || { echo "::error::failed (exit $rc): $command"; failed=1; }
done
exit "$failed"
