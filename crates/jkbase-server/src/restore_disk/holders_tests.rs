//! Whose a process is, told from a made-up `/proc`; and one real process that ends for it. No loop is
//! made or asked for.

use super::*;
use std::os::unix::fs::symlink;

struct Host {
    dir: tempfile::TempDir,
    m: Machine,
}

fn host() -> Host {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    for d in ["proc", "data/cgroup", "data/mail"] {
        std::fs::create_dir_all(dir.path().join(d)).unwrap();
    }
    let m = Machine {
        proc: dir.path().join("proc"),
        ..Machine::new(&data)
    };
    Host { dir, m }
}

impl Host {
    fn at(&self, p: &str) -> PathBuf {
        self.dir.path().join(p)
    }

    fn process(&self, pid: u32, args: &[&str]) {
        let d = self.at(&format!("proc/{pid}"));
        std::fs::create_dir_all(d.join("fd")).unwrap();
        std::fs::write(d.join("cmdline"), args.join("\0") + "\0").unwrap();
        // Of the earlier kind, by its ids and its cgroup.
        for file in ["status", "cgroup"] {
            let own = std::fs::read(format!("/proc/self/{file}")).unwrap();
            std::fs::write(d.join(file), own).unwrap();
        }
    }

    /// The VM `vm` of the data directory `data`, as Firecracker is started for it.
    fn vm(&self, pid: u32, data: &str, vm: &str) {
        let run = self.at(&format!("{data}/run/{vm}"));
        std::fs::create_dir_all(&run).unwrap();
        let sock = run.join("firecracker.sock");
        self.process(
            pid,
            &["/fc/firecracker", "--api-sock", sock.to_str().unwrap()],
        );
    }

    /// A process in the jail of `project` below `parent`, whose root is `root`.
    fn jailed(&self, pid: u32, parent: &str, project: &str, root: &str) {
        let leaf = self.at(&format!("data/cgroup/{parent}/{project}"));
        std::fs::create_dir_all(&leaf).unwrap();
        std::fs::create_dir_all(self.at(root)).unwrap();
        std::fs::write(leaf.join("cgroup.procs"), format!("{pid}\n")).unwrap();
        let sock = format!("run/{project}/firecracker.sock");
        self.process(pid, &["firecracker", "--id", project, "--api-sock", &sock]);
        let cgroup = format!("0::/{parent}/{project}\n");
        std::fs::write(self.at(&format!("proc/{pid}/cgroup")), cgroup).unwrap();
        symlink(self.at(root), self.at(&format!("proc/{pid}/root"))).unwrap();
    }

    fn of(&self, vm: &str) -> Result<Vec<u32>> {
        Ok(self.m.processes(vm)?.into_iter().collect())
    }
}

#[test]
fn a_vm_is_known_by_its_whole_id_and_role() {
    let h = host();
    for (pid, vm) in [
        (10, "a"),
        (11, "ab"),
        (12, "a.db"),
        (13, "ba"),
        (14, "axdb"),
    ] {
        h.vm(pid, "data", vm);
    }
    h.jailed(15, "jkbase-mail", "a", "data/mail/jail/fc-1/a/root");
    h.jailed(16, "jkbase-mail", "ab", "data/mail/jail/fc-1/ab/root");
    h.jailed(17, "jkbase-app", "c", "data/jail/app/fc-1/c/root");
    h.jailed(18, "jkbase-db", "c", "data/jail/db/fc-1/c/root");
    for (vm, pid) in [
        ("a", 10),
        ("ab", 11),
        ("a.db", 12),
        ("a.mail", 15),
        ("ab.mail", 16),
        ("c", 17),
        ("c.db", 18),
    ] {
        assert_eq!(h.of(vm).unwrap(), [pid], "{vm}");
    }
    // One of each kind, as a crash may leave them.
    h.vm(19, "data", "c");
    assert_eq!(h.of("c").unwrap(), [17, 19]);
    for none in ["b", "b.db", "b.mail", "ab.db", "ba.mail"] {
        assert!(h.of(none).unwrap().is_empty(), "{none}");
    }
}

/// What `pkill` would end with the VM, or in its stead, and is something else.
#[test]
fn one_that_only_looks_like_it_is_refused() {
    let h = host();
    h.vm(10, "elsewhere", "a");
    std::fs::create_dir_all(h.at("data/run/a")).unwrap();
    let e = h.of("a").unwrap_err().to_string();
    assert!(e.contains("process 10") && e.contains("is no VM of"), "{e}");
    h.vm(10, "data", "a");
    assert_eq!(h.of("a").unwrap(), [10]);
    let sock = h.at("data/run/a/firecracker.sock");
    let sock = sock.to_str().unwrap();
    // Where a relative one is can't be told. The others have no such socket, and no reap ends them.
    for (args, refused) in [
        (&["tail", sock][..], false),
        (&["x", "--api-sock"], false),
        (&["x", "--api-sock", "data/run/a/firecracker.sock"], true),
    ] {
        h.process(11, args);
        match h.of("a") {
            Ok(own) => assert!(!refused && own == [10], "{args:?}: {own:?}"),
            Err(e) => assert!(refused, "{args:?}: {e}"),
        }
    }
    // The same directory by another name is the same VM.
    symlink(h.at("data"), h.at("link")).unwrap();
    std::fs::remove_dir_all(h.at("proc/11")).unwrap();
    h.vm(10, "link", "a");
    assert_eq!(h.of("a").unwrap(), [10]);

    // A jail's cgroup is the same for every data directory.
    h.jailed(12, "jkbase-mail", "b", "elsewhere/mail/jail/fc-1/b/root");
    std::fs::create_dir_all(h.at("data/mail/jail/fc-1/b/root")).unwrap();
    let e = h.of("b.mail").unwrap_err().to_string();
    assert!(e.contains("process 12"), "{e}");
    // It can't be told.
    std::fs::remove_file(h.at("proc/12/root")).unwrap();
    assert!(h.of("b.mail").is_err());
    std::fs::remove_file(h.at("data/cgroup/jkbase-mail/b/cgroup.procs")).unwrap();
    assert!(h.of("b.mail").is_err());
}

#[test]
fn whoever_has_a_device_open_is_found() {
    let h = host();
    let null = std::fs::metadata("/dev/null").unwrap().rdev();
    for (pid, file) in [(10, "/dev/null"), (11, "/dev/zero"), (12, "/nowhere")] {
        h.process(pid, &["x"]);
        symlink(file, h.at(&format!("proc/{pid}/fd/3"))).unwrap();
    }
    assert_eq!(h.m.users(null).unwrap(), [10].into());
    // What it has open can't be read.
    std::fs::remove_dir_all(h.at("proc/11/fd")).unwrap();
    std::fs::write(h.at("proc/11/fd"), "").unwrap();
    assert!(h.m.users(null).is_err());
}

/// Before anything of the VM is looked at: an image that isn't there, and what a copy left.
#[test]
fn no_disk_or_the_rest_of_a_copy_is_refused() {
    let h = host();
    let image = h.at("data/data-disks/a.img");
    h.vm(10, "data", "a");
    assert!(h.m.look("a", &image).is_err());
    std::fs::create_dir_all(image.parent().unwrap()).unwrap();
    std::fs::write(&image, "").unwrap();
    std::fs::create_dir_all(h.at("data/disk-areas/ab")).unwrap();
    assert!(h.m.look("a", &image).unwrap());
    std::fs::create_dir_all(h.at("data/disk-areas/a")).unwrap();
    let e = h.m.look("a", &image).unwrap_err().to_string();
    assert!(e.contains("cut short"), "{e}");
    assert!(
        !h.m.look("a.mail", &image).unwrap(),
        "a mail disk's copy is apart"
    );
}

/// A real one ends, and its neighbour, whose id begins with the same, runs on.
#[tokio::test]
async fn only_the_vm_ends() {
    let dir = tempfile::tempdir().unwrap();
    let m = Machine::new(dir.path());
    let id = format!("free{}", std::process::id());
    let start = |vm: &str| {
        let run = dir.path().join("run").join(vm);
        std::fs::create_dir_all(&run).unwrap();
        // It waits for a line that never comes.
        std::process::Command::new("bash")
            .args(["-c", "read -r", "firecracker", "--api-sock"])
            .arg(run.join("firecracker.sock"))
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };
    let (mut own, mut db, mut longer) = (
        start(&id),
        start(&format!("{id}.db")),
        start(&format!("{id}0")),
    );
    let is = |c: &std::process::Child| BTreeSet::from([c.id()]);
    // Until it is what it was started as.
    while m.processes(&id).unwrap() != is(&own)
        || m.processes(&format!("{id}0")).unwrap() != is(&longer)
    {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    m.end(&id).await.unwrap();
    assert!(own.wait().unwrap().code().is_none(), "it was killed");
    m.end(&id).await.unwrap();
    for other in [&mut db, &mut longer] {
        assert!(other.try_wait().unwrap().is_none(), "it runs on");
        other.kill().unwrap();
        other.wait().unwrap();
    }
}
