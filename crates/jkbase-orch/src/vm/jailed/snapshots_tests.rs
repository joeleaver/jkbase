//! With a Firecracker that is a few lines here and a tmpfs that is a directory.

use super::super::ram::BESIDES_GUEST;
use super::super::ram::tests::files_in;
use super::super::tests::{config, jail};
use super::super::*;
use crate::vm::snapshot::Room;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct World {
    dir: tempfile::TempDir,
    vm: VmInstance,
}

impl World {
    /// Its Firecracker answers a snapshot with `answer`, or never, after it wrote `mem`.
    fn new(mem: &'static [u8], answer: Option<&'static str>, ram: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut jail = jail(&JailConfig {
            cgroup_mount: dir.path().join("cg"),
            ..config()
        })
        .unwrap();
        std::fs::create_dir_all(&jail.layout.cgroup_dir).unwrap();
        for limit in ["memory.max", "memory.swap.max"] {
            std::fs::write(jail.layout.cgroup_dir.join(limit), "").unwrap();
        }
        if ram {
            jail.ram = Some(Arc::new(Mutex::new(files_in(
                dir.path(),
                MEMORY.len() as u64 + BESIDES_GUEST,
            ))));
        }
        let socket = dir.path().join("s");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let at = dir.path().to_path_buf();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = listener.accept().await.unwrap();
                let mut buf = [0; 4096];
                let n = s.read(&mut buf).await.unwrap();
                let asked = String::from_utf8_lossy(&buf[..n]).into_owned();
                let mut say = Some("204 No Content");
                if asked.contains("/snapshot/create") {
                    let write = |name, what| std::fs::write(at.join(name), what).unwrap();
                    write("mem", mem);
                    write("state", b"state");
                    say = answer;
                }
                let Some(say) = say else {
                    std::mem::forget(s);
                    continue;
                };
                let head = format!("HTTP/1.1 {say}\r\nConnection: close\r\n");
                let none = if say.starts_with("204") {
                    "\r\n"
                } else {
                    "Content-Length: 0\r\n\r\n"
                };
                s.write_all((head + none).as_bytes()).await.unwrap();
            }
        });
        let vm = VmInstance {
            id: "x".into(),
            socket_path: socket.clone(),
            vsock_path: None,
            log_path: dir.path().join("log"),
            // Not a pid there can be.
            handle: FcHandle::Adopted {
                fc_pid: u32::MAX,
                fc_starttime: 1,
            },
            client: FirecrackerClient::pinned(&socket, std::process::id()),
            cgroup_leaf: None,
            out_of_step: AtomicBool::new(false),
            jail: Some(jail),
        };
        Self { dir, vm }
    }

    fn memory_max(&self) -> String {
        let leaf = &self.vm.jail.as_ref().unwrap().layout.cgroup_dir;
        std::fs::read_to_string(leaf.join("memory.max")).unwrap()
    }

    fn in_ram(&self) -> u64 {
        std::fs::metadata(self.dir.path().join("mem"))
            .unwrap()
            .len()
    }

    async fn given_back(&self) {
        while !self.vm.takes_ram_snapshot() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert_eq!(self.memory_max(), LOWERED);
        assert_eq!(self.in_ram(), 0);
    }
}

/// All of its guest's.
const MEMORY: &[u8] = b"memory";
const RAISED: &str = "738197510\n";
const LOWERED: &str = "738197510\n671088640\n";
const OK: Option<&str> = Some("204 No Content");

#[tokio::test]
async fn a_jailed_vm_is_snapshotted_by_way_of_ram() {
    let w = World::new(MEMORY, OK, true);
    assert!(w.vm.takes_ram_snapshot());
    let staged = w.vm.snapshot_into_ram(Room::unchecked()).await.unwrap();
    assert_eq!(w.memory_max(), RAISED);
    assert!(!w.vm.takes_ram_snapshot());
    assert!(w.vm.snapshot_into_ram(Room::unchecked()).await.is_err());
    // It may go on at any moment of the copy; that is no end of the snapshot.
    w.vm.resume().await.unwrap();
    assert_eq!(w.in_ram(), 6);
    let to = w.dir.path().join("kept");
    std::fs::create_dir(&to).unwrap();
    staged.copy_to(&to, &AtomicBool::new(false)).unwrap();
    assert_eq!(std::fs::read(to.join("mem")).unwrap(), b"memory");
    assert_eq!(std::fs::read(to.join("snapshot")).unwrap(), b"state");
    // Already now.
    assert!(w.vm.takes_ram_snapshot());
    w.given_back().await;
}

#[tokio::test]
async fn a_copy_that_is_stopped_or_never_begun_gives_the_ram_back() {
    let w = World::new(MEMORY, OK, true);
    let staged = w.vm.snapshot_into_ram(Room::unchecked()).await.unwrap();
    assert!(
        staged
            .copy_to(w.dir.path(), &AtomicBool::new(true))
            .is_err()
    );
    w.given_back().await;
    let w = World::new(MEMORY, OK, true);
    drop(w.vm.snapshot_into_ram(Room::unchecked()).await.unwrap());
    w.given_back().await;
}

/// The VMM may change its files whenever it likes. What isn't as long as a whole snapshot is none.
#[tokio::test]
async fn files_that_shrink_or_grow_are_an_error() {
    let whole = MEMORY.len() as u64;
    for (file, len, ok) in [
        ("mem", whole, true),
        ("mem", 0, false),
        ("mem", whole - 1, false),
        ("mem", whole + 1, false),
        ("mem", 1 << 40, false),
        ("state", 0, false),
        ("state", BESIDES_GUEST, true),
        ("state", BESIDES_GUEST + 1, false),
    ] {
        let w = World::new(MEMORY, OK, true);
        let staged = w.vm.snapshot_into_ram(Room::unchecked()).await.unwrap();
        let changed = std::fs::File::options()
            .write(true)
            .open(w.dir.path().join(file));
        changed.unwrap().set_len(len).unwrap();
        let to = w.dir.path().join("kept");
        std::fs::create_dir(&to).unwrap();
        let copied = staged.copy_to(&to, &AtomicBool::new(false));
        assert_eq!(copied.is_ok(), ok, "{file} {len}: {copied:?}");
        w.given_back().await;
    }
}

#[tokio::test]
async fn a_refused_snapshot_gives_the_ram_back() {
    let w = World::new(b"half", Some("400 Bad Request"), true);
    assert!(w.vm.snapshot_into_ram(Room::unchecked()).await.is_err());
    w.given_back().await;
}

/// Firecracker goes on writing after we gave up: under its usual limits the kernel would kill it.
#[tokio::test]
async fn a_snapshot_given_up_keeps_its_room_until_firecracker_answers() {
    let w = World::new(b"half", None, true);
    let given_up = tokio::time::timeout(
        Duration::from_millis(300),
        w.vm.snapshot_into_ram(Room::unchecked()),
    );
    assert!(given_up.await.is_err());
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(w.memory_max(), RAISED);
    assert_eq!(w.in_ram(), 4);
    assert!(!w.vm.takes_ram_snapshot());
    w.vm.resume().await.unwrap();
    w.given_back().await;
}

/// Its cgroup is gone by then.
#[tokio::test]
async fn a_dead_vm_gives_the_ram_of_a_snapshot_given_up_back() {
    let w = World::new(b"half", None, true);
    let _ = tokio::time::timeout(
        Duration::from_millis(300),
        w.vm.snapshot_into_ram(Room::unchecked()),
    )
    .await;
    let jail = w.vm.jail.as_ref().unwrap();
    std::fs::remove_dir_all(&jail.layout.cgroup_dir).unwrap();
    jail.reap().await.unwrap();
    while !w.vm.takes_ram_snapshot() {
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert_eq!(w.in_ram(), 0);
}

#[tokio::test]
async fn a_jail_without_ram_snapshots_to_the_disk_only() {
    let w = World::new(MEMORY, OK, false);
    assert!(!w.vm.takes_ram_snapshot());
    let refused = w.vm.snapshot_into_ram(Room::unchecked()).await;
    assert!(refused.is_err());
    assert_eq!(w.memory_max(), "");
}
