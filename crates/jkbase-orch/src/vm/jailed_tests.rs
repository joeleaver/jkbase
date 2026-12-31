//! What needs neither root nor a VM. `examples/jailed_vm_smoke.rs` shows the jail itself.

use super::limits::{file_size_limited, runs_as};
use super::*;
use std::os::unix::fs::MetadataExt;

pub(super) fn config() -> JailConfig {
    JailConfig {
        jailer_bin: "/bin/jailer".into(),
        id: "my-project".into(),
        uid: 200_002,
        chroot_base: "/data/mail/jail".into(),
        cgroup_mount: "/sys/fs/cgroup".into(),
        parent_cgroup: "jkbase-mail".into(),
        api_socket: Default::default(),
        memory_max_bytes: 640 << 20,
        swap_max_bytes: 0,
        cpu_max: "100000 100000".into(),
        pids_max: 32,
        ram_snapshots: false,
    }
}

pub(super) fn jail(config: &JailConfig) -> Result<Jail> {
    Jail::new(
        config,
        Path::new("/bin/firecracker"),
        Path::new("/data/run/x"),
    )
}

#[test]
fn an_id_that_would_be_filtered_into_anothers_is_refused() {
    assert!(jail(&config()).is_ok());
    for id in ["", "foo.mail", "foo/../bar", "foo_bar", &"a".repeat(65)] {
        let c = JailConfig {
            id: id.into(),
            ..config()
        };
        assert!(jail(&c).is_err(), "{id:?}");
    }
}

#[test]
fn a_uid_of_the_system_a_person_or_a_build_is_refused() {
    for uid in [0, 1000, 65_534, 100_000] {
        assert!(jail(&JailConfig { uid, ..config() }).is_err(), "{uid}");
    }
}

#[test]
fn every_limit_is_asked_for() {
    let jail = jail(&config()).unwrap();
    let args: Vec<String> = jail
        .jailer(Path::new("/bin/firecracker"), 512)
        .argv(&jail.layout)
        .into_iter()
        .map(|a| a.into_string().unwrap())
        .collect();
    for want in [
        "memory.max=671088640",
        "memory.swap.max=0",
        "cpu.max=100000 100000",
        "pids.max=32",
        "fsize=603979776",
    ] {
        assert!(args.iter().any(|a| a == want), "{want} in {args:?}");
    }
    let after = |flag: &str| &args[args.iter().position(|a| a == flag).unwrap() + 1];
    assert_eq!(after("--uid"), "200002");
    assert_eq!(after("--gid"), "200002");
    // It is Firecracker's own, so after the jailer's.
    let own = args.iter().position(|a| a == "--").unwrap();
    assert!(args.iter().position(|a| a == "--level").unwrap() > own);
    assert_eq!(after("--level"), "Warn");
}

#[test]
fn only_a_process_wholly_of_the_uid_passes() {
    let status = |uid: &str, gid: &str, groups: &str| {
        format!("Name:\tfc\nUid:\t{uid}\nGid:\t{gid}\nGroups:\t{groups}\n")
    };
    let mine = "7\t7\t7\t7";
    assert!(runs_as(&status(mine, mine, ""), 7));
    assert!(!runs_as(&status(mine, mine, ""), 8));
    assert!(!runs_as(&status("7\t0\t7\t7", mine, ""), 7));
    assert!(!runs_as(&status("7\t7\t0\t7", mine, ""), 7));
    assert!(!runs_as(&status(mine, "7\t7\t0\t7", ""), 7));
    assert!(!runs_as(&status(mine, mine, "0 7"), 7));
    assert!(!runs_as("Name:\tfc\n", 7));
}

#[test]
fn shared_files_must_be_readable_by_all_and_changeable_by_root_alone() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("jail");
    let jail = jail(&JailConfig {
        chroot_base: base,
        ..config()
    })
    .unwrap();
    let src = dir.path().join("layer");
    std::fs::write(&src, "x").unwrap();
    for (mode, ok) in [
        (0o444, true),
        (0o644, true),
        // Root's own is opened to all first; the rest of it is in `staging_tests.rs`.
        (0o400, std::fs::metadata(&src).unwrap().uid() == 0),
        (0o666, false),
        (0o664, false),
    ] {
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(mode)).unwrap();
        let got = jail.shared(&src, &format!("drives/{mode:o}"));
        assert_eq!(got.is_ok(), ok, "{mode:o}: {got:?}");
    }
}

#[test]
fn a_data_disk_that_is_not_a_device_is_refused() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let refused = jail(&config()).unwrap().data_drive().seen_as(file.path());
    assert!(format!("{:#}", refused.unwrap_err()).contains("is not a block device"));
}

#[test]
fn a_file_size_limit_counts_only_if_soft_and_hard_are_set() {
    let line = |v: &str| format!("Max cpu time  1 1 seconds\nMax file size   {v}   bytes\n");
    assert!(file_size_limited(&line("603979776  603979776")));
    assert!(!file_size_limited(&line("unlimited  unlimited")));
    assert!(!file_size_limited(&line("603979776  unlimited")));
    assert!(!file_size_limited(""));
}

/// Only the jail counts, so an adopted VM's Firecracker is told of a device as before.
#[test]
fn an_adopted_vm_opens_its_disk_by_the_path_in_its_jail() {
    let dir = tempfile::tempdir().unwrap();
    let mut vm = VmInstance::adopt("x", dir.path(), 1, 1, None);
    let null = Path::new("/dev/null");
    assert_eq!(vm.data_drive().seen_as(null).unwrap(), null);
    vm.jail = Some(Jail::new(&config(), Path::new("/bin/firecracker"), dir.path()).unwrap());
    // Its own node is a block device's or none.
    let refused = vm.data_drive().seen_as(null).unwrap_err();
    assert!(refused.to_string().contains("is not a block device"));
}

/// P0-JAIL-4: its disk is freed only once this says that the VM is gone.
#[tokio::test]
async fn a_vm_whose_process_died_exists_while_its_cgroup_does() {
    let dir = tempfile::tempdir().unwrap();
    let config = JailConfig {
        cgroup_mount: dir.path().into(),
        ..config()
    };
    let jail = Jail::new(&config, Path::new("/bin/firecracker"), dir.path()).unwrap();
    let leaf = jail.layout.cgroup_dir.clone();
    std::fs::create_dir_all(&leaf).unwrap();
    let vm = VmInstance {
        id: "x".into(),
        socket_path: dir.path().join("s"),
        vsock_path: None,
        log_path: dir.path().join("log"),
        // Not a pid there can be.
        handle: FcHandle::Adopted {
            fc_pid: u32::MAX,
            fc_starttime: 1,
        },
        client: FirecrackerClient::new(&dir.path().join("s")),
        cgroup_leaf: None,
        out_of_step: AtomicBool::new(false),
        jail: Some(jail),
    };
    assert!(vm.alive());
    std::fs::remove_dir(&leaf).unwrap();
    assert!(!vm.alive());
}

/// A sleep that is called off drops its snapshot; the VM goes on and falls asleep again later.
#[test]
fn a_vm_that_went_on_can_be_snapshotted_again() {
    let dir = tempfile::tempdir().unwrap();
    let jail = Jail::new(&config(), Path::new("/bin/firecracker"), dir.path()).unwrap();
    let (first, second) = (dir.path().join("1"), dir.path().join("2"));
    for (to, what) in [(&first, "old"), (&second, "new")] {
        std::fs::create_dir(to).unwrap();
        // As Firecracker does: into the files that are there.
        std::fs::write(&jail.next.0, format!("{what} state")).unwrap();
        std::fs::write(jail.memory_file(), format!("{what} memory")).unwrap();
        // One left over from before is replaced.
        std::fs::write(to.join("snapshot"), "stale").unwrap();
        jail.keep_snapshot(to).unwrap();
        let (state, mem) = crate::vm::snapshot::files_in(to);
        assert_eq!(
            std::fs::read_to_string(state).unwrap(),
            format!("{what} state")
        );
        assert_eq!(
            std::fs::read_to_string(mem).unwrap(),
            format!("{what} memory")
        );
        if what == "old" {
            std::fs::remove_dir_all(to).unwrap();
        }
    }
}

#[tokio::test]
async fn an_endless_answer_is_cut_off() {
    use tokio::io::AsyncWriteExt;
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("s");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        let _ = s.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await;
        while s.write_all(&[b'x'; 65536]).await.is_ok() {}
    });
    let client = FirecrackerClient::pinned(&socket, std::process::id());
    let e = format!("{:#}", client.pause_vm().await.unwrap_err());
    assert!(e.contains("failed to read response body"), "{e}");
}

/// The clock jumps ahead once nothing else can happen.
#[tokio::test(start_paused = true)]
async fn an_answer_that_never_comes_is_given_up() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("s");
    let _silent = tokio::net::UnixListener::bind(&socket).unwrap();
    let client = FirecrackerClient::pinned(&socket, std::process::id());
    let e = format!("{:#}", client.pause_vm().await.unwrap_err());
    assert!(e.contains("didn't answer"), "{e}");
}

/// P0-JAIL-2: a socket another process answers gets no request.
#[tokio::test]
async fn a_pinned_client_talks_to_its_own_process_only() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("s");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let served = tokio::spawn(async move {
        let mut requests = Vec::new();
        for _ in 0..2 {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = [0; 1024];
            let n = s.read(&mut buf).await.unwrap();
            requests.push(n > 0);
            let _ = s
                .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                .await;
        }
        requests
    });
    let me = std::process::id();
    let other = FirecrackerClient::pinned(&socket, me + 1).pause_vm().await;
    assert!(format!("{:#}", other.unwrap_err()).contains("is answered by"));
    FirecrackerClient::pinned(&socket, me)
        .pause_vm()
        .await
        .unwrap();
    assert_eq!(served.await.unwrap(), [false, true]);
}

/// One that won't die, as in an I/O that hangs: the stop ends without having waited for the child.
#[tokio::test(start_paused = true)]
async fn a_stop_gives_up_on_a_process_that_doesnt_die() {
    let dir = tempfile::tempdir().unwrap();
    let config = JailConfig {
        chroot_base: dir.path().join("jail"),
        cgroup_mount: dir.path().join("cg"),
        ..config()
    };
    let jail = jail(&config).unwrap();
    // A leaf that can't be removed, as one with a process in it.
    let leaf = jail.layout.cgroup_dir.clone();
    std::fs::create_dir_all(leaf.join("held")).unwrap();
    let mut child = tokio::process::Command::new("sleep");
    let child = child.arg("600").kill_on_drop(true).spawn().unwrap();
    let mut vm = VmInstance {
        id: "x".into(),
        socket_path: dir.path().join("sock"),
        vsock_path: None,
        log_path: dir.path().join("log"),
        handle: FcHandle::Owned(child),
        client: FirecrackerClient::new(&dir.path().join("sock")),
        cgroup_leaf: None,
        jail: Some(jail),
        out_of_step: AtomicBool::new(false),
    };
    assert!(vm.stop().await.is_err());
    assert!(vm.pid().is_some(), "it was waited for");
    std::fs::remove_dir_all(leaf).unwrap();
    tokio::time::resume();
    vm.stop().await.unwrap();
    assert!(vm.pid().is_none(), "a dead one's exit is collected");
}

/// A jailed Firecracker's socket is in a directory it could once write: a pause asks only that process.
#[test]
fn a_pause_keeps_the_clients_pin() {
    let socket = Path::new("/s");
    assert_eq!(FirecrackerClient::pinned(socket, 7).api().pid, Some(7));
    assert_eq!(FirecrackerClient::new(socket).api().pid, None);
}

#[test]
fn a_named_socket_is_the_vms_own_and_fits() {
    let named = |name: &str| ApiSocket::Named(name.into());
    let of = |api_socket| {
        jail(&JailConfig {
            api_socket,
            ..config()
        })
    };
    let plain = of(ApiSocket::Plain).unwrap();
    assert_eq!(plain.layout.api_sock_arg, "run/firecracker.socket");
    assert_eq!(plain.vmms_dirs().len(), 4);
    let jail = of(named("shop.v2")).unwrap();
    assert_eq!(jail.layout.api_sock_arg, "run/shop.v2/firecracker.sock");
    let root = &jail.layout.chroot_root;
    assert_eq!(
        jail.layout.host_socket,
        root.join("run/shop.v2/firecracker.sock")
    );
    let args = jail
        .jailer(Path::new("/bin/firecracker"), 512)
        .argv(&jail.layout);
    assert!(args.iter().any(|a| a == "run/shop.v2/firecracker.sock"));
    // P0-JAIL-1: taken back with the others, before the one it is in.
    let dirs = jail.vmms_dirs();
    assert_eq!(dirs[..2], [root.join("run/shop.v2"), root.join("run")]);
    assert_eq!(dirs.len(), 5);
    assert!(of(named(&"a".repeat(86))).is_ok());
    for bad in ["", ".", "..", ".v2", "a/b", "a b", &"a".repeat(87)] {
        assert!(of(named(bad)).is_err(), "{bad:?}");
    }
}

/// P0-JAIL-4: until the last process is gone nothing of the chroot is touched; then every release's goes.
#[tokio::test(start_paused = true)]
async fn a_chroot_goes_only_after_its_cgroup() {
    let dir = tempfile::tempdir().unwrap();
    let jail = Jail::new(
        &JailConfig {
            chroot_base: dir.path().join("jail"),
            cgroup_mount: dir.path().join("cg"),
            ..config()
        },
        Path::new("/bin/firecracker"),
        dir.path(),
    )
    .unwrap();
    let base = dir.path().join("jail");
    let mine = ["firecracker/my-project/root/snap", "old/my-project/root"].map(|d| base.join(d));
    let others = base.join("old/other/root");
    for d in mine.iter().chain([&others]) {
        std::fs::create_dir_all(d).unwrap();
    }
    let leaf = jail.layout.cgroup_dir.clone();
    std::fs::create_dir_all(leaf.join("held")).unwrap();
    assert!(jail.reap().await.is_err());
    assert!(mine.iter().all(|d| d.exists()));
    std::fs::remove_dir_all(&leaf).unwrap();
    jail.reap().await.unwrap();
    assert!(mine.iter().all(|d| !d.parent().unwrap().exists()));
    assert!(others.exists());
    jail.reap().await.expect("nothing is left to do");
}
