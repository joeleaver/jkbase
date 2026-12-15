//! A build VM's inputs ([`BuildVmConfig`], including the host [`SealFn`]) and what a run
//! reports back ([`BuildOutcome`], [`BuildRun`], [`BuildVmExit`]).

use anyhow::Result;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::time::Duration;

/// Host action that **seals** a build: tears down the network (deletes the TAP /
/// drops the route) so the COMPILE phase runs offline. Called once, on the
/// guest's fetch-complete console marker or at the fetch deadline — whichever is
/// first. Host-enforced: the guest has no API to bring the network back. MUST return
/// `Err` unless the network is verifiably gone — the build VM is then killed rather
/// than left to compile online.
pub type SealFn = Box<dyn Fn() -> Pin<Box<dyn Future<Output = Result<()>> + Send>> + Send + Sync>;

/// The host disk a seal-time cache capture may use ([`BuildVmConfig::cache_capture_room`]). The
/// copy writes up to the live image's allocated size; it is skipped (nothing persists, the
/// build still succeeds) when that exceeds either bound, so a guest that filled its cache can't
/// make the capture eat disk the host never set aside for it.
pub struct CaptureRoom {
    /// The capture allowance the host reserved for this VM before booting it.
    pub allowance_bytes: u64,
    /// Free space on the cache's filesystem minus the host's reserve, read at the seal (on the
    /// blocking pool: it may stat the filesystem). `Err` skips the capture (fail closed).
    pub headroom: std::sync::Arc<dyn Fn() -> Result<u64> + Send + Sync>,
}

/// Inputs for one ephemeral build VM. Read-only images (`toolchain_rootfs`,
/// `source_drive`, `kernel_path`) must already exist, be world-readable
/// (`0o444`), and live on the same filesystem as `chroot_base` (they are
/// hard-linked into the jail). The read-write scratch/output images are
/// preallocated inside the jail at the given sizes.
pub struct BuildVmConfig {
    pub jailer_bin: PathBuf,
    pub firecracker_bin: PathBuf,
    pub kernel_path: PathBuf,

    /// Read-only root device: the curated, content-addressed toolchain image.
    pub toolchain_rootfs: PathBuf,
    /// Read-only drive carrying the immutable source snapshot.
    pub source_drive: PathBuf,
    /// Size of the throwaway read-write scratch/overlay drive (preallocated).
    pub scratch_size_bytes: u64,
    /// Destination the output image is moved to (as raw bytes, never mounted)
    /// after the VM exits, for the build pipeline to validate.
    pub output_drive: PathBuf,
    /// Size of the (preallocated) read-write output drive.
    pub output_size_bytes: u64,
    /// Optional persistent per-project cache image. Moved into the jail for the
    /// build; afterwards the image to keep (see `persist_cache_from_seal`) is handed
    /// back as a [`ReturnedCache`] beside this path — never renamed onto it. Promoting
    /// it is the caller's decision ([`super::BuildVm::run_returning_cache`]).
    pub cache_drive: Option<PathBuf>,
    /// Persist the cache only as it stood AT THE SEAL (design §9 P2-7). The host
    /// pauses the VM at the seal, seals, copies the cache image (raw sparse bytes,
    /// never parsed — P0-3), and resumes; after the run that copy, never the live
    /// image, becomes the persistent cache. So nothing written while the build was
    /// offline — a dependency's `build.rs`, a proc-macro — can plant state (a
    /// `$CARGO_HOME` config, a git-db hook) that runs in a later build's network-up
    /// FETCH. Anything short of a completed capture persists NOTHING: a run that never
    /// sealed (including every build on a host without a build network), a failed
    /// pause/seal/copy, a guest that never reported `CACHE_SYNCED_MARKER`. `false` →
    /// the live image always persists. Ignored without `cache_drive`.
    pub persist_cache_from_seal: bool,
    /// The compile cache image (design `rust-compile-cache-design.md`): moved into the jail and
    /// attached as `ccache` (`vdf`) only once the seal has succeeded; until then the guest sees
    /// an all-zero placeholder. Handed back in [`BuildVmExit::compile_cache`] only when the
    /// guest flushed it after the attach and the VM powered off by itself. Requires
    /// `cache_drive`, `persist_cache_from_seal` and `seal` (it is always `vdf`, and nothing
    /// network-up may ever read it); a run asking for it without them is refused.
    pub compile_cache: Option<PathBuf>,
    /// Bounds the seal-time capture's copy (see [`CaptureRoom`]). `None` = unbounded, for
    /// callers that keep no host disk budget (smoke harnesses). Ignored unless capturing.
    pub cache_capture_room: Option<CaptureRoom>,
    /// The host I/O group this build's host-side helpers run in (drive `fallocate`/`mkfs`,
    /// the cache capture's `cp`): this build's own throttle group under the build cap, never
    /// another build's ([`crate::host_io`]). [`crate::host_io::BuildIo::unplaced`] = plain.
    pub host_io: crate::host_io::BuildIo,

    pub vcpu_count: u32,
    pub mem_size_mib: u32,
    /// Guest CID for the log vsock (logs only — artifacts go via the output
    /// drive, not vsock).
    pub vsock_cid: Option<u32>,
    /// Hard wall-clock ceiling. Orthogonal to the cgroup limits: cgroups bound
    /// instantaneous resource use, this bounds total wall time.
    pub timeout: Duration,

    // --- containment ---
    /// `--chroot-base-dir`. Default `<data_dir>/jailer`; MUST be same-fs as the
    /// drive images.
    pub chroot_base: PathBuf,
    /// cgroup-v2 mount, default `/sys/fs/cgroup`.
    pub cgroup_mount: PathBuf,
    /// Dedicated non-root build uid/gid (default 100000).
    pub uid: u32,
    pub gid: u32,
    /// Root-owned parent cgroup whose ceilings the jailed uid cannot raise.
    pub parent_cgroup: String,
    pub cgroup_pids_max: u32,
    pub cgroup_mem_max_bytes: u64,
    /// cgroup-v2 `cpu.max` value, e.g. `"400000 100000"` (4 vCPU equiv).
    pub cgroup_cpu_max: String,
    /// Process-wide `RLIMIT_FSIZE` (bytes) on Firecracker via `--resource-limit
    /// fsize=`. It bounds EVERY file FC writes — chiefly the RW drive backing
    /// files — so it MUST be >= the largest RW drive (scratch/output/cache), or a
    /// guest write past the limit's offset SIGXFSZ-kills the VM. It is not the
    /// build-artifact cap (that is the fixed output-drive size). `None` → unbounded.
    pub fsize_limit_bytes: Option<u64>,
    /// Console-log byte ceiling. Firecracker's stdout/stderr are piped (never an
    /// inherited fd) and drained into a byte-capped [`BoundedLog`]: past this many
    /// bytes output is discarded after a one-time marker, so a hostile guest
    /// spamming `ttyS0` can neither fill the host partition nor block on a full pipe.
    ///
    /// [`BoundedLog`]: super::console::BoundedLog
    pub console_log_max_bytes: u64,
    /// Custom seccomp filter; `None` keeps firecracker's built-in advanced one.
    pub seccomp_filter: Option<PathBuf>,
    /// Network namespace; `None` → the build VM has no network at all.
    pub netns: Option<PathBuf>,

    // --- egress / fetch-then-seal (design §9) ---
    /// Host TAP the guest reaches the network through (the egress proxy). `None`
    /// → an offline build (single-phase). When set, the build is two-phase:
    /// FETCH (network up) → host-enforced SEAL (TAP torn down) → COMPILE (offline).
    pub tap_device: Option<String>,
    pub guest_mac: Option<String>,
    pub guest_ip: Option<String>,
    pub gateway_ip: Option<String>,
    /// Egress proxy URL exposed to the build (becomes `HTTP(S)_PROXY`), passed to
    /// the guest via the kernel cmdline (`jkbase.proxy=`).
    pub egress_proxy: Option<String>,
    /// Language hint (e.g. `"bun"`) for the in-VM lifecycle's detect, passed via
    /// the kernel cmdline (`jkbase.lang=`). `None` → the guest auto-detects.
    pub lang_hint: Option<String>,
    /// Request the layered artifact (content-addressed erofs layers + index.json)
    /// instead of the flat `rootfs.tar.gz` — passed as `jkbase.export=layered`.
    pub export_layered: bool,
    /// Build a WASM function (one `wasi:http` component → `/out/function.wasm`) instead
    /// of a server — passed as `jkbase.kind=function`. The in-VM lifecycle then runs the
    /// function-builder (language-dispatched) rather than the server buildpacks.
    pub build_function: bool,
    /// Build a STATIC site (a buildpack that produces a static tree, e.g. trunk →
    /// `dist/`) instead of a server — passed as `jkbase.kind=static`. The in-VM
    /// lifecycle runs the normal buildpack detect/build but exports a plain
    /// `/out/static.tar.gz` the host untars into the served site location. Mutually
    /// exclusive with `build_function`.
    pub build_static: bool,
    /// Build strategy override for the in-VM lifecycle's detect, passed via the
    /// kernel cmdline (`jkbase.builder=`). `Some("dockerfile")` forces the
    /// Dockerfile escape-hatch buildpack; `None` → normal language detection.
    pub builder_hint: Option<String>,
    /// Dockerfile path relative to the build subdir (the app_dir), passed via
    /// `jkbase.dockerfile=` when `builder = "dockerfile"`. `None` → the buildpack
    /// defaults to `Dockerfile`.
    pub dockerfile: Option<String>,
    /// Build SUBDIR within the mounted context (`/src`) where detect/build run, passed
    /// via `jkbase.build_subdir=`. `None` or `"."` → the build runs at the context root
    /// (today's behaviour). A non-`.` value is set when a monorepo `context` is mounted
    /// wider than the target's `source`, so `../sibling` path-deps resolve inside `/src`.
    pub build_subdir: Option<String>,
    /// Two-phase Dockerfile mode: the stage the guest builds ONLINE before it signals
    /// fetch-complete, passed as `jkbase.fetch_stage=`; the rest builds after the seal,
    /// offline. `None` → single-phase. Must satisfy
    /// [`jkbuild_types::dockerfile::is_valid_stage_name`]: the VM refuses to boot otherwise,
    /// rather than silently building single-phase.
    pub fetch_stage: Option<String>,
    /// Max wall-time the FETCH phase may hold the network before the host
    /// force-seals — even if the guest never signals fetch-complete (so a hostile
    /// build gets the network for at most this long).
    pub fetch_deadline: Duration,
    /// Host seal action (see [`SealFn`]). Ignored when `tap_device` is `None`.
    pub seal: Option<SealFn>,
}

/// Why a build VM stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildOutcome {
    /// The guest powered itself off within the timeout — the build ran to
    /// completion. Success vs failure is read later from the output drive.
    Completed,
    /// The VM died abnormally — firecracker exited non-zero or was signal-killed
    /// (e.g. a cgroup OOM-kill). The build did not complete; output is unusable.
    Crashed {
        code: Option<i32>,
        signal: Option<i32>,
    },
    /// The wall-clock timeout tripped before the guest exited; the VM was
    /// force-killed. Billed for the minutes it consumed.
    TimedOut,
}

/// What sealed a build's network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SealCause {
    /// The guest printed the fetch-complete marker.
    Signalled,
    /// `fetch_deadline` passed first: the fetch phase was cut off.
    Deadline,
}

/// One build VM run: its [`BuildOutcome`] plus resource usage captured at
/// teardown, for build-minute metering (design §8).
#[derive(Debug, Clone, Copy)]
pub struct BuildRun {
    pub outcome: BuildOutcome,
    /// What sealed the network, if it was sealed (`None`: no build network, or the VM ended
    /// before either happened). Lets the caller name the phase a build failed in.
    pub seal: Option<SealCause>,
    /// Total CPU the build cgroup consumed (microseconds), from `cpu.stat` read
    /// just before the cgroup is reaped; `None` if unreadable.
    ///
    /// OBSERVABILITY ONLY — deliberately NOT the billing basis. The cgroup runs at
    /// `cpu.max = 400%`, so billing this charged a parallel build up to 4 quota-
    /// seconds per wall-second against a cap denominated in build-MINUTES. Bill
    /// [`Self::wall`] instead; the wall-clock timeout is what bounds a runaway build.
    pub cpu_usec: Option<u64>,
    /// Wall-clock from stage→exit (or timeout-kill), excluding teardown. THE BILLING
    /// BASIS: it starts before drive staging and boot, so every VM bills ≥1 s.
    pub wall: Duration,
}

/// A cache image a run hands back for the caller to promote or discard: a regular file
/// (never a symlink), fsynced, beside `cache_drive` (same fs, outside the jail), at a
/// path unique to this run. Until the caller acts, the persistent cache path is EMPTY
/// (its image was moved into the jail). The caller must rename or delete it; any it
/// leaves is swept by [`super::sweep_cache_leftovers`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReturnedCache {
    pub path: PathBuf,
    /// `true` = the seal-time capture; `false` = the live image (legacy mode).
    pub sealed: bool,
}

/// Everything one build VM run reports: its result, plus the cache image to keep —
/// returned on failure too (a compile that fails after a clean seal keeps its fetch).
#[derive(Debug)]
pub struct BuildVmExit {
    pub result: Result<BuildRun>,
    pub cache: Option<ReturnedCache>,
    /// The compile cache image to keep ([`BuildVmConfig::compile_cache`]).
    pub compile_cache: Option<ReturnedCache>,
}
