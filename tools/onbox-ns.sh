#!/usr/bin/env bash
# Run a test that makes or flushes network rules in a network and mount namespace of its own, so
# that it can't reach the machine's rules, links or /var/jkbase. Cgroups, loop devices, processes
# and /run stay shared. As root:
#
#   tools/onbox-ns.sh <test-bin> --ignored --nocapture mail_fence_onbox
set -euo pipefail
if [ "${1:-}" != --in ]; then
    exec unshare --mount --net --propagation private "$0" --in "$@"
fi
shift
[ "$(readlink /proc/self/ns/net)" != "$(readlink /proc/1/ns/net)" ]
mount -t sysfs sysfs /sys
mount -t cgroup2 cgroup2 /sys/fs/cgroup
if [ -d /var/jkbase ]; then mount -t tmpfs -o ro,size=4k tmpfs /var/jkbase; fi
ip link set lo up
exec nice -n 10 "$@"
