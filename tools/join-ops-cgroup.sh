# Sourced, not run: move the calling shell (and so everything it starts) into the
# `jkbase-ops` cgroup, whose low io.weight makes its disk I/O yield to tenant VMs.
#
# For operator jobs that write in bulk on a live host: the deploy's release compile
# (tools/deploy-server.sh) and toolchain rebakes (tools/rebake-toolchains.sh). On spinning
# disks either one, at the default weight, held tenants' cold reads for seconds
# (docs/build-io-priority-design.md). jkbase-server creates and weighs the cgroup at
# startup; it is deliberately NOT under jkbase-build, whose leaves the server kills on
# every start/stop (that would kill the deploy that restarted it).
#
# Best-effort: without the cgroup (a server that predates it, a dev box with no build
# cgroup) the job runs as before, with a warning. Needs sudo (moving a process between
# cgroups is root's), which both callers use anyway.
jkbase_join_ops_cgroup() {
    local cg="${JKBASE_OPS_CGROUP:-/sys/fs/cgroup/jkbase-ops}"
    if [ ! -d "$cg" ]; then
        echo "[io] WARNING: no $cg (server predates it?) — this job competes with tenants for the disk" >&2
        return 0
    fi
    if echo $$ | sudo tee "$cg/cgroup.procs" >/dev/null; then
        echo "[io] running in $cg ($(cat "$cg/io.weight" 2>/dev/null | head -1 || echo 'weight n/a')): yields the disk to tenants"
    else
        echo "[io] WARNING: could not join $cg — this job competes with tenants for the disk" >&2
    fi
}
jkbase_join_ops_cgroup
