#!/bin/sh
# jkbase build-runner — the guest init (PID 1) baked into build-VM *toolchain*
# images as /sbin/init. ONE build VM builds ONE target (per-target model; see
# design §12). It runs untrusted tenant build logic; the host-side jail
# (jkbase-orch::build_vm + jailer) is the security boundary, not this script.
#
# Drive contract (set by jkbase-orch::build_vm::configure_and_wait):
#   /dev/vda  toolchain rootfs   (RO root, this image)
#   /dev/vdb  scratch            (RW, throwaway; empty ext4 from stage_rw_prealloc)
#   /dev/vdc  source snapshot    (RO ext4, this target's source subdir)
#   /dev/vdd  output             (RW, empty ext4; host reads it back out-of-band)
#   /dev/vde  cache              (RW, optional, per-project)
#
# CoW overlay: the build runs chroot'd into an overlay of scratch-over-toolchain,
# so it sees a WRITABLE rootfs (cargo/npm/pip write all over /) while the
# toolchain image stays read-only and shared across builds — all writes land on
# the throwaway scratch upper.
#
# Network model (fetch-then-seal, design §9). When the host attaches a NIC it
# passes `jkbase.proxy=<url>` on the kernel cmdline. Then the build is TWO-PHASE:
#   FETCH   — `build.sh fetch`  runs with HTTP(S)_PROXY set (network up via the
#             allowlist egress proxy); on completion we print FETCH-COMPLETE.
#   SEAL    — the HOST tears the TAP down (host-enforced; we just observe eth0's
#             carrier drop — we have no API to bring it back).
#   COMPILE — `build.sh compile` runs with the network gone.
# With no `jkbase.proxy=` (offline build) we run `build.sh` once, unchanged.
#
# Contract: write artifacts + a `status` file (the build exit code) + a
# `build.log` to the output drive, then `reboot -f` — on x86 that is what makes
# the firecracker process exit (poweroff does NOT; see the FAQ).

set +e

mount -t proc     proc     /proc 2>/dev/null
mount -t sysfs    sysfs    /sys  2>/dev/null
mount -t devtmpfs devtmpfs /dev  2>/dev/null
mount -t tmpfs    tmpfs    /tmp  2>/dev/null

mkdir -p /scratch /src /out /cache
mount               /dev/vdb /scratch 2>/dev/null || echo "[build-runner] WARN: no scratch drive"
mount -t ext4 -o ro /dev/vdc /src     2>/dev/null || echo "[build-runner] WARN: no source drive"
mount               /dev/vdd /out     2>/dev/null || echo "[build-runner] WARN: no output drive"
mount               /dev/vde /cache   2>/dev/null   # optional

# Egress proxy URL from the kernel cmdline (empty = offline build).
PROXY=$(sed -n 's/.*jkbase\.proxy=\([^ ]*\).*/\1/p' /proc/cmdline 2>/dev/null)

run_phase() {
    # $1 = root prefix ("" = current root, "/newroot" = overlay)
    # $2 = phase arg passed to build.sh ("" | "fetch" | "compile")
    # $3 = proxy URL to export (empty = none)
    root="${1:-/}"
    phase="$2"
    penv=""
    if [ -n "$3" ]; then
        penv="http_proxy=$3 https_proxy=$3 HTTP_PROXY=$3 HTTPS_PROXY=$3"
    fi
    if [ -f /src/build.sh ]; then
        chroot "$root" /bin/sh -c \
            "cd /work 2>/dev/null; SRC=/src OUT=/out CACHE=/cache $penv sh /src/build.sh $phase >>/out/build.log 2>&1"
        return $?
    fi
    echo "no /src/build.sh found" >>/out/build.log
    return 127
}

# Uptime in whole seconds (no `date` applet in the image; /proc is mounted above).
# Prints nothing if /proc/uptime is unreadable or not a number: callers must not
# treat an empty result as a time (wait_for_seal falls back to a loop bound).
uptime_s() {
    up=
    read -r up _ 2>/dev/null </proc/uptime
    up="${up%%.*}"
    case "$up" in
        ''|*[!0-9]*) ;;
        *) echo "$up" ;;
    esac
}

# One seal probe: exit 0 if a TCP connect to $1:$2 succeeds (proxy reachable),
# non-zero if it fails. Same semantics as jkbuild's `wait_for_seal` (connect, then
# drop): only the connect is observed, never the session.
#
# Regression note: this used to be `nc -w 1 host port </dev/null`. busybox `-w`
# bounds only the CONNECT; once connected, nc waits for the peer to close (stdin
# EOF does not end it). A probe that connected just before the host deleted the
# TAP then hung forever: the proxy's idle close (egress.rs, 20s) was sent into a
# TAP that no longer existed, so no FIN/RST ever reached the guest, and the build
# timed out after `[seal] FETCH-COMPLETE` (flaky onbox::fetch_seal under load).
# Now `-e /bin/true` replaces nc with `true` the moment the connect succeeds, so a
# connected probe exits 0 at once and closes the socket, and `timeout` is a hard
# backstop on the whole probe. A probe `timeout` had to kill (exit >= 128) counts
# as REACHABLE: the connect phase is bounded by `-w 1`, so a kill means it got
# past the connect, and "reachable" is the fail-closed answer either way (it only
# delays the seal; the 300s cap still holds).
probe_proxy() {
    timeout 3 nc -w 1 "$1" "$2" -e /bin/true </dev/null >/dev/null 2>&1
    # sh has no locals: never name this `rc`, which do_build holds fetch's exit in.
    probe_rc=$?
    [ "$probe_rc" -eq 0 ] || [ "$probe_rc" -ge 128 ]
}

# Block until the host has sealed the network (deleted the TAP): the proxy must be
# unreachable on 3 CONSECUTIVE probes. Fails closed — never "compiling anyway": the
# compile phase runs dependency code that must not have the network (design §9 P2-7).
# Returns 1 if the seal isn't confirmed within 300s of wall time (the host is gone,
# e.g. restarted mid-build): the build then fails without compiling and the VM powers
# off. The host owns the TAP; we cannot bring the network back.
# The bound holds without a clock too: every round sleeps >= 1s, so a cap of 300
# rounds is never shorter than the 300s deadline, and it still fires if uptime_s
# can't read /proc/uptime (an empty deadline would otherwise never expire).
wait_for_seal() {
    seal_host=$(echo "$PROXY" | sed 's|^[a-z]*://||; s|/.*||; s|:.*||')
    seal_port=$(echo "$PROXY" | sed 's|^[a-z]*://[^:/]*:||; s|/.*||')
    [ -z "$seal_port" ] && seal_port=80
    down=0
    rounds=0
    deadline=
    now=$(uptime_s)
    if [ -n "$now" ]; then
        deadline=$((now + 300))
    else
        echo "[seal] WARNING: /proc/uptime unreadable; bounding the wait at 300 probe rounds"
    fi
    while [ "$down" -lt 3 ]; do
        rounds=$((rounds + 1))
        now=$(uptime_s)
        if [ "$rounds" -gt 300 ] || { [ -n "$deadline" ] && [ -n "$now" ] && [ "$now" -ge "$deadline" ]; }; then
            echo "[seal] ERROR: network not sealed within 300s; refusing to compile"
            return 1
        fi
        if probe_proxy "$seal_host" "$seal_port"; then
            down=0
        else
            down=$((down + 1))
        fi
        sleep 1
    done
    echo "[seal] network sealed (proxy $seal_host:$seal_port unreachable); compiling offline"
}

# Run the build under root prefix $1, one-shot (offline) or two-phase (networked).
do_build() {
    root="$1"
    if [ -n "$PROXY" ]; then
        echo "[build-runner] networked build via proxy $PROXY (fetch-then-seal)"
        run_phase "$root" fetch "$PROXY"
        rc=$?
        # Flush fetch's writes BEFORE announcing it: the host may copy the cache drive
        # at the seal, and only does so after seeing CACHE-SYNCED (crates/jkbase-orch
        # build_vm::CACHE_SYNCED_MARKER). Keep the two lines in this order.
        # Only the real cache drive: a /cache that failed to mount must not report synced.
        grep -q "^/dev/vde /cache " /proc/mounts && sync && echo "[seal] CACHE-SYNCED"
        echo "[seal] FETCH-COMPLETE"
        # Wait for the seal even after a failed fetch, so the host still captures the
        # cache instead of dropping it.
        wait_for_seal || return 1
        if [ "$rc" -ne 0 ]; then
            return "$rc"
        fi
        run_phase "$root" compile ""
        return $?
    fi
    run_phase "$root" "" ""
    return $?
}

RC=127
mkdir -p /scratch/upper /scratch/work /scratch/workspace /newroot
if mount -t overlay overlay \
        -o lowerdir=/,upperdir=/scratch/upper,workdir=/scratch/work /newroot 2>/out/overlay.err; then
    # Make the IO drives + virtual filesystems visible inside the writable root.
    mkdir -p /newroot/src /newroot/out /newroot/cache /newroot/work /newroot/proc /newroot/dev /newroot/tmp
    mount -o bind /src             /newroot/src   2>/dev/null
    mount -o bind /out             /newroot/out   2>/dev/null
    mount -o bind /cache           /newroot/cache 2>/dev/null
    mount -o bind /scratch/workspace /newroot/work 2>/dev/null
    mount -t proc proc             /newroot/proc  2>/dev/null
    mount -o bind /dev             /newroot/dev   2>/dev/null
    mount -t tmpfs tmpfs           /newroot/tmp   2>/dev/null
    echo "[build-runner] CoW overlay active; building in a writable rootfs"
    do_build /newroot
    RC=$?
    sync
    umount /newroot/tmp /newroot/proc /newroot/dev /newroot/src /newroot/out /newroot/cache /newroot/work 2>/dev/null
    umount /newroot 2>/dev/null
else
    echo "[build-runner] WARN: overlay unavailable; building without a writable rootfs"
    mount -o bind /scratch /work 2>/dev/null || mkdir -p /work
    do_build ""
    RC=$?
fi

echo "$RC" >/out/status
echo "[build-runner] build exit=$RC; artifacts written to output drive"

sync
umount /out 2>/dev/null
reboot -f
