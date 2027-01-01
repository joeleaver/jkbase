use super::*;
use std::process::{Child, Command, Stdio};

/// A real process that is called what the Firecracker of the VM `id` is, and waits for a line that never
/// comes. Of this kind, by its ids and its cgroup.
pub(crate) async fn stand_in(run: &Path, id: &str) -> Child {
    let child = Command::new("bash")
        .args(["-c", "read -r", "firecracker", "--api-sock"])
        .arg(run.join(id).join("firecracker.sock"))
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    // Until it is what it was started as.
    while !running(Path::new("/proc"), id)
        .unwrap()
        .iter()
        .any(|fc| fc.pid == child.id())
    {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    child
}

fn status(uids: &str, gids: &str) -> String {
    format!("Name:\tfc\nUid:\t{uids}\nGid:\t{gids}\nGroups:\t0\n")
}

/// One id of the eight is another, and it isn't of this kind.
#[test]
fn all_ids_have_to_fit() {
    let all = "7\t7\t7\t7";
    let fit = |uids: &str, gids: &str| ids_are(&status(uids, gids), (7, 7));
    assert!(fit(all, all));
    for n in 0..4 {
        let mut ids = ["7"; 4];
        ids[n] = "210007";
        let one = ids.join("\t");
        assert!(!fit(&one, all) && !fit(all, &one), "{n}");
    }
    assert!(!fit("7\t7\t7", all) && !fit("", ""));
    assert!(!ids_are("", (7, 7)));
}

#[test]
fn the_current_kind_is_told_by_the_first_directory_alone() {
    for current in [
        "0::/jkbase-app/shop",
        "0::/jkbase-db/shop\n",
        "0::/jkbase-mail/shop",
        "0::/jkbase-app",
    ] {
        assert!(is_currents(current), "{current}");
    }
    // A project may be called what such a directory is.
    for none in [
        "0::/jkbase-runtime/jkbase-app",
        "0::/jkbase-runtime/shop",
        "0::/system.slice/jkbase.service",
        "0::/jkbase-apps/shop",
        "0::/",
        "",
    ] {
        assert!(!is_currents(none), "{none}");
    }
}

#[test]
fn a_socket_is_a_whole_ids() {
    let line =
        |id: &str| format!("/fc\0--api-sock\0/data/run/{id}/firecracker.sock\0").into_bytes();
    let of = |line: &[u8], id: &str| socket_of(line, id).is_some();
    assert!(of(&line("a"), "a") && of(&line("shop.db"), "shop.db"));
    for (other, id) in [
        ("ab", "a"),
        ("ba", "a"),
        ("shopxdb", "shop.db"),
        ("shop.db", "shop"),
        ("shop", "shop.db"),
    ] {
        assert!(!of(&line(other), id), "{other} for {id}");
    }
    // A path may be relative.
    assert!(of(b"fc\0--api-sock\0run/a/firecracker.sock\0", "a"));
    // It is somebody else who looks at it, or there is none.
    for none in [
        &b""[..],
        b"fc\0--api-sock\0",
        b"tail\0-f\0/data/run/a/firecracker.sock\0",
        b"fc\0--api-sock\0/b/firecracker.sock\0--log\0/data/run/a/firecracker.sock\0",
        b"sh\0-c\0fc --api-sock /data/run/a/firecracker.sock\0",
    ] {
        assert!(!of(none, "a"), "{}", String::from_utf8_lossy(none));
    }
}

/// A made-up `/proc`.
struct Proc(tempfile::TempDir);

impl Proc {
    fn process(&self, pid: u32, socket: &str, uid: u32, cgroup: &str) {
        let dir = self.0.path().join(pid.to_string());
        std::fs::create_dir_all(&dir).unwrap();
        let gid = known_ids().1;
        let all = |id: u32| [id.to_string().as_str(); 4].join("\t");
        let stat = format!("{pid} (fire) cker) S {} 77 0", ["1"; 18].join(" "));
        for (file, text) in [
            ("cmdline", format!("fc\0--api-sock\0{socket}\0")),
            ("status", status(&all(uid), &all(gid))),
            ("cgroup", format!("0::{cgroup}\n")),
            ("stat", stat),
        ] {
            std::fs::write(dir.join(file), text).unwrap();
        }
    }

    fn found(&self, id: &str) -> Vec<u32> {
        let mut found: Vec<u32> = running(self.0.path(), id)
            .unwrap()
            .iter()
            .map(|fc| {
                assert_eq!(fc.starttime, 77);
                fc.pid
            })
            .collect();
        found.sort();
        found
    }
}

/// Whatever a process calls itself, it is only found if the kernel says that it is of this kind.
#[test]
fn a_command_line_alone_finds_nobody() {
    let p = Proc(tempfile::tempdir().unwrap());
    let me = known_ids().0;
    let sock = "/data/run/shop/firecracker.sock";
    p.process(10, sock, me, "/jkbase-runtime/shop");
    p.process(11, sock, me + 1, "/jkbase-runtime/shop");
    p.process(12, sock, me, "/jkbase-app/evil");
    p.process(13, sock, 210_007, "/jkbase-app/evil");
    p.process(14, "run/shop/firecracker.sock", 210_008, "/jkbase-app/shop");
    p.process(
        15,
        "/data/run/shop.db/firecracker.sock",
        me,
        "/jkbase-runtime/shop.db",
    );
    assert_eq!(p.found("shop"), [10]);
    assert_eq!(p.found("shop.db"), [15]);
    assert!(p.found("sho").is_empty());
    for (pid, is) in [
        (10, true),
        (11, false),
        (12, false),
        (13, false),
        (99, false),
    ] {
        assert_eq!(is_one(p.0.path(), pid), Ok(is), "{pid}");
    }
    // What can't be read is no "nobody".
    let status = p.0.path().join("10/status");
    std::fs::remove_file(&status).unwrap();
    std::fs::create_dir(&status).unwrap();
    assert!(is_one(p.0.path(), 10).is_err() && running(p.0.path(), "shop").is_err());
}

/// A real one ends, and its neighbours, whose ids only look alike, run on.
#[tokio::test]
async fn a_reap_ends_the_vm_and_no_other() {
    let dir = tempfile::tempdir().unwrap();
    let id = format!("reap{}", std::process::id());
    let mut own = stand_in(dir.path(), &id).await;
    let mut others = [
        stand_in(dir.path(), &format!("{id}.db")).await,
        stand_in(dir.path(), &format!("{id}0")).await,
    ];
    reap(&id).await.unwrap();
    assert!(own.wait().unwrap().code().is_none(), "it was killed");
    reap(&id).await.expect("there is none");
    for other in &mut others {
        assert!(other.try_wait().unwrap().is_none(), "it runs on");
        other.kill().unwrap();
        other.wait().unwrap();
    }
}
