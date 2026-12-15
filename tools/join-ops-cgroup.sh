# Sourced, not run: move the calling shell (and so everything it starts) into the
# `jkbase-ops` cgroup, whose io.max cap makes its disk I/O yield to tenant VMs.
#
# For operator jobs that write in bulk on a live host: the deploy's release compile
# (tools/deploy-server.sh) and toolchain rebakes (tools/rebake-toolchains.sh). On spinning
# disks either one, uncapped, held tenants' cold reads for seconds
# (docs/build-io-priority-design.md). jkbase-server creates and weighs the cgroup at
# startup (caps it); it is deliberately NOT under jkbase-build, whose leaves the server kills on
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
        local cap
        cap=$(head -1 "$cg/io.max" 2>/dev/null)
        echo "[io] running in $cg (io.max: ${cap:-none}): yields the disk to tenants"
    else
        echo "[io] WARNING: could not join $cg — this job competes with tenants for the disk" >&2
    fi
}
jkbase_join_ops_cgroup
