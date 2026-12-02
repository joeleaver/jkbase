//! Spawning a supervised server process: the legacy chroot path and the layered
//! overlay + pivot_root path, the per-server env contract, and log capture.

use crate::log_sink::LogSink;
use anyhow::{Context, Result};
use std::ffi::CString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::ptr;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tracing::{info, warn};

use super::{ServerManifest, VolumeMount};

pub(super) fn remount_rw(target: &str) {
    use std::ffi::CString;
    use std::ptr;

    let tgt = CString::new(target).unwrap();
    let ret = unsafe {
        libc::mount(
            ptr::null(),
            tgt.as_ptr(),
            ptr::null(),
            libc::MS_REMOUNT,
            ptr::null(),
        )
    };
    if ret != 0 {
        tracing::warn!(
            target = target,
            error = %std::io::Error::last_os_error(),
            "remount rw failed"
        );
    }
}

pub(super) fn extract_tarball(tarball: &Path, target: &Path) -> Result<()> {
    if target.exists() {
        std::fs::remove_dir_all(target)?;
    }
    std::fs::create_dir_all(target)?;

    let file = std::fs::File::open(tarball)?;
    let gz = flate2::read::GzDecoder::new(file);
    let mut archive = tar::Archive::new(gz);
    archive.set_preserve_permissions(true);
    archive.unpack(target)?;

    Ok(())
}

const BASE_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Apply the per-server env every server process gets, plus its manifest env.
/// `extra_path` (e.g. the bun bin dir) is appended to PATH when set.
///
/// `image_self` marks a self-contained image server (the `builder = "dockerfile"`
/// escape hatch): it carries its own userland, so the image's own `PATH`/`HOME`/
/// `HOSTNAME` (from the OCI config, in `manifest.env`) must WIN — we only supply a
/// default when the image left one unset, and the `/opt/bun` PATH append is
/// irrelevant. `PORT` stays platform-authoritative in BOTH modes (the routing
/// contract), applied last so no manifest env can clobber it. For the normal
/// (layered) path, the platform sets PATH/HOME/HOSTNAME authoritatively as before.
fn apply_server_env(
    std_cmd: &mut std::process::Command,
    manifest: &ServerManifest,
    extra_path: &str,
    image_self: bool,
) {
    std_cmd.env_clear();
    // Tenant/build-supplied env FIRST (build-time `NODE_ENV` + host-injected project
    // secrets), so the platform-reserved vars below win where they apply. The host
    // already filters reserved keys (PORT/HOME/HOSTNAME/PATH) out of secret injection,
    // so a secret can never reach the reserved set — only the BUILD (e.g. an image's
    // OCI Env) populates PATH/HOME here, which is exactly what image_self honours.
    for (key, value) in &manifest.env {
        std_cmd.env(key, value);
    }
    // PORT is the routing contract — authoritative in every mode, applied last.
    std_cmd.env("PORT", manifest.port.to_string());

    if image_self {
        // Honour the image's own userland; default only what it didn't set.
        if !manifest.env.contains_key("HOME") {
            std_cmd.env("HOME", "/root");
        }
        if !manifest.env.contains_key("HOSTNAME") {
            std_cmd.env("HOSTNAME", "0.0.0.0");
        }
        if !manifest.env.contains_key("PATH") {
            std_cmd.env("PATH", BASE_PATH);
        }
    } else {
        std_cmd.env("HOME", "/root");
        std_cmd.env("HOSTNAME", "0.0.0.0");
        let path = if extra_path.is_empty() {
            BASE_PATH.to_string()
        } else {
            format!("{BASE_PATH}:{extra_path}")
        };
        std_cmd.env("PATH", path);
    }
    std_cmd.stdout(Stdio::piped());
    std_cmd.stderr(Stdio::piped());
}

/// Drain the child's stdout/stderr into the shared log sink.
fn attach_log_readers(child: &mut Child, name: &str, logs: &Arc<LogSink>) {
    let server_name = name.to_string();
    if let Some(stdout) = child.stdout.take() {
        let sink = logs.clone();
        let sname = server_name.clone();
        tokio::spawn(async move {
            let reader = BufReader::new(stdout);
            let mut lines = reader.lines();
            while let Ok(Some(line)) = lines.next_line().await {
                sink.push(&sname, "stdout", line).await;
            }
        });
    }
    if let Some(stderr) = child.stderr.take() {
        let sink = logs.clone();
        let sname = server_name.clone();
        tokio::spawn(async move {
            let reader = BufReader::new(stderr);
            let mut lines = reader.lines();
            while let Ok(Some(line)) = lines.next_line().await {
                sink.push(&sname, "stderr", line).await;
            }
        });
    }
}

/// Legacy flat server: chroot into a self-contained rootfs tree. Used only for
/// pre-layered deployments; new server builds are layered (see
/// [`spawn_server_layered`]).
pub(super) fn spawn_server_chroot(
    name: &str,
    manifest: &ServerManifest,
    rootfs_dir: &Path,
    logs: &Arc<LogSink>,
) -> Result<Child> {
    use std::os::unix::process::CommandExt;

    if manifest.cmd.is_empty() {
        anyhow::bail!("server '{name}' has empty cmd");
    }

    let chroot_dir = rootfs_dir.to_path_buf();
    let working_dir = manifest
        .working_dir
        .clone()
        .unwrap_or_else(|| "/".to_string());

    let mut std_cmd = std::process::Command::new(&manifest.cmd[0]);
    if manifest.cmd.len() > 1 {
        std_cmd.args(&manifest.cmd[1..]);
    }
    apply_server_env(&mut std_cmd, manifest, "", false);

    unsafe {
        std_cmd.pre_exec(move || {
            if libc::chroot(
                CString::new(chroot_dir.to_string_lossy().as_bytes())
                    .map_err(|_| io::Error::other("invalid chroot path"))?
                    .as_ptr(),
            ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            let wd = CString::new(working_dir.as_bytes())
                .map_err(|_| io::Error::other("invalid working dir"))?;
            if libc::chdir(wd.as_ptr()) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let mut child = Command::from(std_cmd)
        .spawn()
        .with_context(|| format!("failed to spawn server '{name}': {:?}", manifest.cmd))?;

    attach_log_readers(&mut child, name, logs);
    info!(server = %name, pid = ?child.id(), cmd = ?manifest.cmd, "server process started (chroot: {})", rootfs_dir.display());
    Ok(child)
}

/// Where each layered server's overlay scratch (upper/work/merged) lives. On
/// tmpfs because the agent root is a read-only erofs/ext4 image.
const LAYER_RUN_BASE: &str = "/tmp/jkbase-run";

/// DNS resolver written into each runtime container's `/etc/resolv.conf`: the runtime
/// BRIDGE GATEWAY (172.16.0.1), where the host runs a DNS forwarder (jkbase-server's
/// `dns_forwarder`, which relays to the host's own resolver; see tools/setup-bridge.sh).
/// Without this an app can reach literal IPs but cannot resolve hostnames. We point at the
/// gateway rather than a public resolver because many hosts (e.g. OVH) block outbound UDP/53
/// to public resolvers — a UDP/53 query to the LOCAL gateway always works, and the host
/// forwards upstream however it can (provider-agnostic, works for every DNS client).
const RUNTIME_RESOLV_CONF: &str = "nameserver 172.16.0.1\noptions edns0\n";

/// Layered server: compose `lowerdir=app:runtime:base` over a tmpfs upper, then
/// run the server in its own mount namespace pivoted into that composed root.
/// This replaces chroot for the layered (erofs) runtime — each server gets a
/// private root assembled from the shared platform layers plus its own app layer.
/// The base/runtime layers are shared (RO) across every server in the VM; only
/// the tmpfs upper and the app layer differ.
pub(super) fn spawn_server_layered(
    name: &str,
    manifest: &ServerManifest,
    lowerdirs: &[PathBuf],
    logs: &Arc<LogSink>,
) -> Result<Child> {
    use std::os::unix::process::CommandExt;

    if manifest.cmd.is_empty() {
        anyhow::bail!("server '{name}' has empty cmd");
    }
    if lowerdirs.is_empty() {
        anyhow::bail!("layered server '{name}' has no layers");
    }

    // Per-server overlay scratch on tmpfs. upper/work hold the container's runtime
    // writes; merged is the composed root the child pivots into.
    let run_dir = PathBuf::from(LAYER_RUN_BASE).join(name);
    let upper = run_dir.join("upper");
    let work = run_dir.join("work");
    let merged = run_dir.join("merged");
    for d in [&upper, &work, &merged] {
        std::fs::create_dir_all(d)
            .with_context(|| format!("create overlay scratch {}", d.display()))?;
    }

    // A single lowerdir is a self-contained image (image/self = the `builder =
    // "dockerfile"` / OCI case): it owns its full userland, possibly including a curated
    // /etc/resolv.conf (custom resolver / search / ndots).
    let image_self = lowerdirs.len() == 1;

    // Give the container working DNS: write /etc/resolv.conf into the overlay UPPER dir, so it
    // shadows the lower and appears in the merged root the child pivots into. FORCE it even for a
    // self-contained image (`image_self`): the guest's ONLY reachable resolver is the bridge
    // gateway (`172.16.0.1`) — it has no route to any other nameserver (public UDP/53 is NAT'd out
    // but blackholed by many hosts, and 127.0.0.53 is dead inside the VM). An image-shipped
    // resolv.conf (a baked `127.0.0.53`, an empty file → glibc's `127.0.0.1`, or a static public
    // resolver) therefore points at a resolver the guest can't reach → `EAI_AGAIN` and a
    // multi-second-per-lookup stall (hit live deploying TeamSpeak 3, a Dockerfile image). So we
    // never honour the image's file — we overwrite unconditionally. Best-effort: a write failure
    // degrades to whatever the image shipped, not a server crash.
    let etc = upper.join("etc");
    if let Err(e) = std::fs::create_dir_all(&etc)
        .and_then(|()| std::fs::write(etc.join("resolv.conf"), RUNTIME_RESOLV_CONF))
    {
        warn!(server = %name, error = %e, "failed to write container resolv.conf; DNS may not resolve");
    }

    let working_dir = manifest
        .working_dir
        .clone()
        .unwrap_or_else(|| "/".to_string());

    // Volumes (mirroring the flat chroot path's graceful degradation): only bind
    // when the data disk is mounted, and create the source dir host-side first.
    // Without this, a missing/failed data disk would hard-fail the server in the
    // post-fork child (an opaque exit + restart loop) instead of warn-and-skip.
    let volumes: Vec<VolumeMount> = if manifest.volumes.is_empty() {
        Vec::new()
    } else if std::path::Path::new("/mnt/data").exists() {
        manifest
            .volumes
            .iter()
            .filter_map(|v| {
                let src = PathBuf::from("/mnt/data/volumes").join(&v.name);
                match std::fs::create_dir_all(&src) {
                    Ok(()) => Some(v.clone()),
                    Err(e) => {
                        warn!(server = %name, volume = %v.name, error = %e, "cannot create volume source; skipping");
                        None
                    }
                }
            })
            .collect()
    } else {
        for v in &manifest.volumes {
            warn!(server = %name, volume = %v.name, "no data disk mounted; skipping volume");
        }
        Vec::new()
    };

    // Precompute the whole namespace recipe as CStrings before the fork — the
    // pre_exec closure runs between fork and exec and must not allocate.
    let setup = LayeredSetup::build(&merged, &upper, &work, lowerdirs, &volumes, &working_dir)
        .with_context(|| format!("build layered setup for '{name}'"))?;

    let mut std_cmd = std::process::Command::new(&manifest.cmd[0]);
    if manifest.cmd.len() > 1 {
        std_cmd.args(&manifest.cmd[1..]);
    }
    // image_self (a single self-contained lowerdir) computed above: no shared base/
    // runtime beneath it, so honour the image's own PATH/HOME and skip /opt/bun.
    let extra_path = if image_self { "" } else { "/opt/bun/bin" };
    apply_server_env(&mut std_cmd, manifest, extra_path, image_self);

    unsafe {
        std_cmd.pre_exec(move || setup.enter());
    }

    let mut child = Command::from(std_cmd).spawn().with_context(|| {
        format!(
            "failed to spawn layered server '{name}': {:?}",
            manifest.cmd
        )
    })?;

    attach_log_readers(&mut child, name, logs);
    info!(
        server = %name,
        pid = ?child.id(),
        cmd = ?manifest.cmd,
        layers = lowerdirs.len(),
        "layered server process started (overlay+pivot_root)"
    );
    Ok(child)
}

/// An allocation-free, pre-built recipe for composing one layered server's root
/// and pivoting into it from inside the post-fork child. All paths are CStrings
/// so [`enter`](Self::enter) only issues syscalls.
struct LayeredSetup {
    overlay_opts: CString, // lowerdir=...:...,upperdir=...,workdir=...
    merged: CString,       // overlay mountpoint == new root
    put_old: CString,      // merged/oldroot
    proc_target: CString,  // merged/proc
    sys_target: CString,   // merged/sys
    dev_target: CString,   // merged/dev
    shm_target: CString,   // merged/dev/shm
    oldroot_dir: CString,  // merged/oldroot (mkdir before pivot)
    volume_binds: Vec<(CString, CString)>, // (host src, merged/<mount>)
    working_dir: CString,  // chdir target inside the new root
    // constant fs labels, precomputed to keep enter() allocation-free
    c_slash: CString,
    c_overlay: CString,
    c_proc: CString,
    c_sysfs: CString,
    c_devtmpfs: CString,
    c_tmpfs: CString,
    shm_opts: CString,      // "size=64m,mode=1777" — /dev/shm tmpfs bound + sticky
    c_oldroot_abs: CString, // "/oldroot" after pivot
}

impl LayeredSetup {
    fn build(
        merged: &Path,
        upper: &Path,
        work: &Path,
        lowerdirs: &[PathBuf],
        volumes: &[VolumeMount],
        working_dir: &str,
    ) -> Result<Self> {
        let lower = lowerdirs
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(":");
        let opts = format!(
            "lowerdir={lower},upperdir={},workdir={}",
            upper.to_string_lossy(),
            work.to_string_lossy()
        );
        let cstr = |s: &str| CString::new(s).context("path contains NUL");
        let cpath = |p: &Path| {
            CString::new(p.to_string_lossy().as_bytes().to_vec()).context("path contains NUL")
        };

        let volume_binds = volumes
            .iter()
            .map(|v| {
                let src = PathBuf::from("/mnt/data/volumes").join(&v.name);
                let dst = merged.join(v.mount.trim_start_matches('/'));
                Ok((cpath(&src)?, cpath(&dst)?))
            })
            .collect::<Result<Vec<_>>>()?;

        Ok(Self {
            overlay_opts: cstr(&opts)?,
            merged: cpath(merged)?,
            put_old: cpath(&merged.join("oldroot"))?,
            proc_target: cpath(&merged.join("proc"))?,
            sys_target: cpath(&merged.join("sys"))?,
            dev_target: cpath(&merged.join("dev"))?,
            shm_target: cpath(&merged.join("dev/shm"))?,
            oldroot_dir: cpath(&merged.join("oldroot"))?,
            volume_binds,
            working_dir: cstr(working_dir)?,
            c_slash: cstr("/")?,
            c_overlay: cstr("overlay")?,
            c_proc: cstr("proc")?,
            c_sysfs: cstr("sysfs")?,
            c_devtmpfs: cstr("devtmpfs")?,
            c_tmpfs: cstr("tmpfs")?,
            shm_opts: cstr("size=64m,mode=1777")?,
            c_oldroot_abs: cstr("/oldroot")?,
        })
    }

    /// Runs in the post-fork child. Builds the overlay root, mounts proc/sys/dev
    /// and volumes inside it, then `pivot_root`s in — all in a fresh, private
    /// mount namespace so nothing leaks back to the agent. Returns on the first
    /// failed syscall (the child's exec then aborts and the parent sees the error).
    fn enter(&self) -> io::Result<()> {
        unsafe {
            // Private mount namespace: pivot_root requires the new root and its
            // parent to not be shared, and keeps our mounts out of the agent's view.
            if libc::unshare(libc::CLONE_NEWNS) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::mount(
                ptr::null(),
                self.c_slash.as_ptr(),
                ptr::null(),
                libc::MS_REC | libc::MS_PRIVATE,
                ptr::null(),
            ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            // Compose the overlay root (lower=app:runtime:base, upper=tmpfs).
            if libc::mount(
                self.c_overlay.as_ptr(),
                self.merged.as_ptr(),
                self.c_overlay.as_ptr(),
                0,
                self.overlay_opts.as_ptr().cast(),
            ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            // proc/sys/dev inside the new root (mkdir best-effort — the base layer
            // already carries the skeleton; ignore EEXIST).
            libc::mkdir(self.proc_target.as_ptr(), 0o555);
            if libc::mount(
                self.c_proc.as_ptr(),
                self.proc_target.as_ptr(),
                self.c_proc.as_ptr(),
                0,
                ptr::null(),
            ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            libc::mkdir(self.sys_target.as_ptr(), 0o555);
            if libc::mount(
                self.c_sysfs.as_ptr(),
                self.sys_target.as_ptr(),
                self.c_sysfs.as_ptr(),
                0,
                ptr::null(),
            ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            libc::mkdir(self.dev_target.as_ptr(), 0o755);
            if libc::mount(
                self.c_devtmpfs.as_ptr(),
                self.dev_target.as_ptr(),
                self.c_devtmpfs.as_ptr(),
                0,
                ptr::null(),
            ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            // /dev/shm: POSIX shared memory (`shm_open`) + process-shared pthread mutexes/condvars.
            // Docker provides it (a 64 MiB tmpfs) by default, so off-the-shelf apps assume it
            // exists — TeamSpeak's accounting service + its process-shared mutexes abort with
            // "mutex lock failed: Invalid argument" without it. Mount into the freshly-mounted
            // devtmpfs at `/dev/shm`, size-capped (64 MiB) so a tenant can't turn it into unbounded
            // host memory pressure, mode 1777 (world-writable + sticky, like Docker's). Best-effort:
            // a mount failure just degrades to no-/dev/shm (the prior behaviour), never fatal — an
            // app that needs it will surface its own clear error, one that doesn't is unaffected.
            libc::mkdir(self.shm_target.as_ptr(), 0o755);
            let _ = libc::mount(
                self.c_tmpfs.as_ptr(),
                self.shm_target.as_ptr(),
                self.c_tmpfs.as_ptr(),
                0,
                self.shm_opts.as_ptr().cast(),
            );
            // Bind persistent volumes (data disk) into the new root. Best-effort: a
            // volume that vanished between the host-side check and here must not kill
            // the server — it runs without that volume, matching the flat path's
            // graceful skip (the host-side check above is the observable warning).
            for (src, dst) in &self.volume_binds {
                libc::mkdir(dst.as_ptr(), 0o755);
                let _ = libc::mount(
                    src.as_ptr(),
                    dst.as_ptr(),
                    ptr::null(),
                    libc::MS_BIND | libc::MS_REC,
                    ptr::null(),
                );
            }
            // pivot_root into the composed view.
            libc::mkdir(self.oldroot_dir.as_ptr(), 0o755);
            if libc::chdir(self.merged.as_ptr()) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::syscall(
                libc::SYS_pivot_root,
                self.merged.as_ptr(),
                self.put_old.as_ptr(),
            ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            // Now rooted at the overlay; detach the old root lazily.
            if libc::chdir(self.c_slash.as_ptr()) != 0 {
                return Err(io::Error::last_os_error());
            }
            libc::umount2(self.c_oldroot_abs.as_ptr(), libc::MNT_DETACH);
            // Land in the app's working directory (e.g. /app).
            if libc::chdir(self.working_dir.as_ptr()) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }
}

pub(super) fn bind_mount(src: &Path, dst: &Path) {
    use std::ffi::CString;
    use std::ptr;

    let src_c = CString::new(src.to_string_lossy().as_bytes()).unwrap();
    let dst_c = CString::new(dst.to_string_lossy().as_bytes()).unwrap();

    let ret = unsafe {
        libc::mount(
            src_c.as_ptr(),
            dst_c.as_ptr(),
            ptr::null(),
            libc::MS_BIND,
            ptr::null(),
        )
    };
    if ret != 0 {
        tracing::error!(
            src = %src.display(),
            dst = %dst.display(),
            error = %std::io::Error::last_os_error(),
            "bind mount failed"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn apply_server_env_reserved_vars_win_over_manifest_env() {
        let mut env = HashMap::new();
        env.insert("DOMAIN".to_string(), "forumall.jkbase.app".to_string());
        env.insert("NODE_ENV".to_string(), "production".to_string());
        // A hostile/buggy manifest (or a project secret) tries to clobber reserved vars.
        env.insert("PORT".to_string(), "9999".to_string());
        env.insert("PATH".to_string(), "/evil".to_string());
        let manifest = ServerManifest {
            port: 3000,
            cmd: vec!["/opt/bun/bin/bun".into(), "run".into(), "start".into()],
            env,
            working_dir: Some("/app".into()),
            health_check: None,
            volumes: vec![],
        };
        let mut cmd = std::process::Command::new("true");
        apply_server_env(&mut cmd, &manifest, "/opt/bun/bin", false);
        let envs: HashMap<String, String> = cmd
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_str()?.to_string(), v?.to_str()?.to_string())))
            .collect();
        // Injected env/secret reaches the container...
        assert_eq!(
            envs.get("DOMAIN").map(String::as_str),
            Some("forumall.jkbase.app")
        );
        assert_eq!(envs.get("NODE_ENV").map(String::as_str), Some("production"));
        // ...but the platform sets the reserved vars authoritatively (manifest loses).
        assert_eq!(
            envs.get("PORT").map(String::as_str),
            Some("3000"),
            "platform PORT wins"
        );
        assert_ne!(
            envs.get("PATH").map(String::as_str),
            Some("/evil"),
            "platform PATH wins"
        );
        assert!(envs.get("PATH").is_some_and(|p| p.contains("/opt/bun/bin")));
        assert_eq!(envs.get("HOME").map(String::as_str), Some("/root"));
    }

    #[test]
    fn apply_server_env_image_self_honours_image_path_home_but_forces_port() {
        // An image/self server's OCI Env (in manifest.env) owns PATH/HOME; PORT is
        // still platform-authoritative. (Secrets can't reach PATH/HOME — the host
        // filters reserved keys at injection — so manifest.env here is the image's.)
        let mut env = HashMap::new();
        env.insert("PATH".to_string(), "/usr/local/bin:/sbin:/bin".to_string());
        env.insert("HOME".to_string(), "/home/node".to_string());
        env.insert("NODE_ENV".to_string(), "production".to_string());
        env.insert("PORT".to_string(), "9999".to_string()); // image's EXPOSE/Env loses to platform
        let manifest = ServerManifest {
            port: 3000,
            cmd: vec!["/usr/local/bin/node".into(), "server.js".into()],
            env,
            working_dir: Some("/app".into()),
            health_check: None,
            volumes: vec![],
        };
        let mut cmd = std::process::Command::new("true");
        apply_server_env(&mut cmd, &manifest, "", true);
        let envs: HashMap<String, String> = cmd
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_str()?.to_string(), v?.to_str()?.to_string())))
            .collect();
        // The image's own PATH/HOME win (NOT clobbered, no /opt/bun appended).
        assert_eq!(
            envs.get("PATH").map(String::as_str),
            Some("/usr/local/bin:/sbin:/bin")
        );
        assert_eq!(envs.get("HOME").map(String::as_str), Some("/home/node"));
        assert!(
            !envs["PATH"].contains("/opt/bun"),
            "no bun PATH for an image server"
        );
        // PORT remains the routing contract regardless of mode.
        assert_eq!(
            envs.get("PORT").map(String::as_str),
            Some("3000"),
            "platform PORT wins"
        );
        assert_eq!(envs.get("NODE_ENV").map(String::as_str), Some("production"));

        // And when the image sets NO PATH/HOME, the platform defaults fill in.
        let manifest2 = ServerManifest {
            port: 3000,
            cmd: vec!["/server".into()],
            env: HashMap::new(),
            working_dir: None,
            health_check: None,
            volumes: vec![],
        };
        let mut cmd2 = std::process::Command::new("true");
        apply_server_env(&mut cmd2, &manifest2, "", true);
        let envs2: HashMap<String, String> = cmd2
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_str()?.to_string(), v?.to_str()?.to_string())))
            .collect();
        assert_eq!(envs2.get("HOME").map(String::as_str), Some("/root"));
        assert_eq!(envs2.get("PATH").map(String::as_str), Some(BASE_PATH));
    }
}
