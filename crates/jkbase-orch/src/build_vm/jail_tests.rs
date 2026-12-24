//! Two runs under one VM id, through the real [`BuildVm::run_returning_cache`], with a stand-in
//! jailer: it marks the jail's output image as its guest would and "powers off" when told to.
//! The jail is shared state, so whatever one run finds or leaves there the other one gets.

use super::*;
use std::path::PathBuf;
use std::time::Instant;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const ID: &str = "b1-s-app";
const WAIT: Duration = Duration::from_secs(20);

struct Host {
    dir: tempfile::TempDir,
}

/// One project's build: its own workspace files and jailer, in the host's one chroot base.
struct Build {
    name: &'static str,
    dir: PathBuf,
    cfg: Arc<BuildVmConfig>,
}

impl Host {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        for d in ["jail", "cg"] {
            std::fs::create_dir(dir.path().join(d)).unwrap();
        }
        Self { dir }
    }

    fn layout(&self) -> JailerLayout {
        let d = self.dir.path();
        JailerLayout::new(&d.join("jail"), &d.join("cg"), "build", "fc", ID)
    }

    fn build(&self, name: &'static str) -> Build {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = self.dir.path().join(name);
        std::fs::create_dir(&dir).unwrap();
        for f in ["kernel", "toolchain", "source"] {
            std::fs::write(dir.join(f), name).unwrap();
        }
        let jailer = dir.join("jailer");
        std::fs::write(
            &jailer,
            format!(
                "#!/bin/sh\nprintf {name} > {out}\ntouch {d}/up\n\
                 while [ ! -e {d}/off ]; do sleep 0.02; done\n",
                out = self.layout().drives_dir.join("output.img").display(),
                d = dir.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&jailer, std::fs::Permissions::from_mode(0o755)).unwrap();
        // The files' owner, so the chown into the jail needs no root.
        let me = std::fs::metadata(&dir).unwrap();
        let cfg = Arc::new(BuildVmConfig {
            jailer_bin: jailer,
            firecracker_bin: PathBuf::from("/fc"),
            kernel_path: dir.join("kernel"),
            toolchain_rootfs: dir.join("toolchain"),
            source_drive: dir.join("source"),
            scratch_size_bytes: 1 << 20,
            output_drive: dir.join("output.img"),
            output_size_bytes: 1 << 20,
            cache_drive: None,
            persist_cache_from_seal: false,
            compile_cache: None,
            cache_capture_room: None,
            host_io: crate::host_io::BuildIo::unplaced(),
            vcpu_count: 1,
            mem_size_mib: 128,
            vsock_cid: None,
            timeout: WAIT,
            chroot_base: self.dir.path().join("jail"),
            cgroup_mount: self.dir.path().join("cg"),
            uid: me.uid(),
            gid: me.gid(),
            parent_cgroup: "build".into(),
            cgroup_pids_max: 1,
            cgroup_mem_max_bytes: 1,
            cgroup_cpu_max: "max".into(),
            fsize_limit_bytes: None,
            console_log_max_bytes: 4096,
            seccomp_filter: None,
            netns: None,
            tap_device: None,
            guest_mac: None,
            guest_ip: None,
            gateway_ip: None,
            egress_proxy: None,
            lang_hint: None,
            export_layered: false,
            build_function: false,
            build_static: false,
            builder_hint: None,
            dockerfile: None,
            build_subdir: None,
            fetch_stage: None,
            fetch_deadline: WAIT,
            seal: None,
        });
        Build { name, dir, cfg }
    }

    /// The Firecracker API in whatever jail is at the shared path now: accepts everything.
    fn serve_api(&self) -> tokio::task::JoinHandle<()> {
        use std::os::fd::AsRawFd;
        // Bound through the open dir: a temp dir's path may not fit sun_path.
        let run = std::fs::File::open(self.layout().chroot_root.join("run")).unwrap();
        let at = format!("/proc/self/fd/{}/firecracker.socket", run.as_raw_fd());
        let listener = tokio::net::UnixListener::bind(at).unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let _ = s.read(&mut [0u8; 4096]).await;
                    let _ = s
                        .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                        .await;
                });
            }
        })
    }
}

impl Build {
    fn start(&self) -> tokio::task::JoinHandle<BuildVmExit> {
        let (cfg, run) = (self.cfg.clone(), self.dir.join("run"));
        tokio::spawn(async move { BuildVm::run_returning_cache(ID, &cfg, &run).await })
    }

    /// Wait until its VM is up, or its run ended without one (`false`).
    async fn up(&self, run: &tokio::task::JoinHandle<BuildVmExit>) -> bool {
        let deadline = Instant::now() + WAIT;
        while !self.dir.join("up").exists() {
            if run.is_finished() {
                return false;
            }
            assert!(Instant::now() < deadline, "{} never booted", self.name);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        true
    }

    fn power_off(&self) {
        std::fs::write(self.dir.join("off"), "").unwrap();
    }

    /// What its caller would collect and publish.
    fn output(&self) -> String {
        std::fs::read(&self.cfg.output_drive)
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_else(|_| "(none)".into())
    }
}

/// `early` is running when `late` starts under the same id; `first_off` powers off first.
async fn overlap(late_ends_first: bool) {
    let host = Host::new();
    let (early, late) = (host.build("early"), host.build("late"));
    let early_run = early.start();
    assert!(early.up(&early_run).await, "the jail was free");
    let _api = host.serve_api();
    // Past its last API call, so it is waiting on its guest.
    tokio::time::sleep(Duration::from_millis(500)).await;

    let late_run = late.start();
    let _late_api = late.up(&late_run).await.then(|| host.serve_api());
    tokio::time::sleep(Duration::from_millis(500)).await;
    let late_exit = if late_ends_first {
        late.power_off();
        let exit = late_run.await.unwrap();
        early.power_off();
        exit
    } else {
        early.power_off();
        while !early_run.is_finished() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        late.power_off();
        late_run.await.unwrap()
    };
    let early_exit = early_run.await.unwrap();

    assert_eq!(
        (early.output().as_str(), late.output().as_str()),
        ("early", "(none)"),
        "each build's output must be its own (early, late)"
    );
    assert_eq!(early_exit.result.unwrap().outcome, BuildOutcome::Completed);
    let refusal = format!("{:#}", late_exit.result.unwrap_err());
    assert!(refusal.contains("already exists"), "{refusal}");
    assert!(!host.layout().chroot_id_dir.exists(), "torn down once");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_run_under_a_live_id_never_supplies_its_output() {
    overlap(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_run_under_a_live_id_never_takes_its_output() {
    overlap(true).await;
}
