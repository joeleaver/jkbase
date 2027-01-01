use super::*;
use earlier::tests::stand_in;

pub(super) fn launcher(dir: &Path) -> Launcher {
    Launcher {
        data_dir: dir.join("data"),
        firecracker_bin: dir.join("fc/firecracker"),
        cgroup_mount: dir.join("cg"),
        earlier_launch: false,
    }
}

/// The VMs of project `shop`, and the names of their places.
const PLACES: [(&str, &str, &str); 3] = [
    ("shop", "jkbase-app", "jail/app"),
    ("shop.db", "jkbase-db", "jail/db"),
    ("shop.mail", "jkbase-mail", "mail/jail"),
];

/// The operator's switch is for apps and databases alone.
#[test]
fn only_the_switch_starts_an_earlier_kind_and_never_for_mail() {
    let dir = tempfile::tempdir().unwrap();
    let (now, mut switched) = (launcher(dir.path()), launcher(dir.path()));
    switched.earlier_launch = true;
    for role in VmRole::ALL {
        assert_eq!(now.starts_as(*role), Kind::Current, "{role:?}");
        let kind = match role {
            VmRole::App | VmRole::Db => Kind::Earlier,
            VmRole::Mail => Kind::Current,
        };
        assert_eq!(switched.starts_as(*role), kind, "{role:?}");
    }
}

/// A jail whose process won't go is an error, however little there is to find by path, and no other
/// role's or project's.
#[tokio::test(start_paused = true)]
async fn a_vm_is_gone_only_when_its_jail_is() {
    for (id, cgroup, _) in PLACES {
        let dir = tempfile::tempdir().unwrap();
        let l = launcher(dir.path());
        let (project, role) = split_vm_id(id);
        l.reap(id).await.expect("there is none");
        let long = id.replace("shop", &"a".repeat(65));
        l.reap(&long).await.expect("there can't be one");
        // A leaf that can't be removed, as one with a process in it.
        let leaf = dir.path().join("cg").join(cgroup).join(project);
        std::fs::create_dir_all(leaf.join("held")).unwrap();
        assert!(l.reap(id).await.is_err(), "{id}");
        assert!(l.jail_is_clear(id).is_err());
        assert!(l.jail_is_clear(&id.replace("shop", "blog")).is_ok());
        for (other, _, _) in PLACES.into_iter().filter(|(other, ..)| *other != id) {
            assert!(l.jail_is_clear(other).is_ok(), "{other} beside {id}");
            l.reap(other).await.unwrap();
        }
        assert_eq!(l.jails(role).unwrap(), ["shop"]);
    }
}

/// Something of each kind under one id: neither is taken for the VM, both are to go, and what can go
/// does.
#[tokio::test]
async fn both_kinds_have_to_be_gone() {
    let dir = tempfile::tempdir().unwrap();
    let l = launcher(dir.path());
    let id = format!("both{}", std::process::id());
    let mut fc = stand_in(dir.path(), &id).await;
    let (pid, since) = (fc.id(), crate::adoption::proc_starttime(fc.id()).unwrap());
    let adopt = || l.adopt(&id, "tap5", pid, since);
    assert_eq!(l.kind_of(&id, pid).unwrap(), Some(Kind::Earlier));
    assert_eq!(Kind::of(&adopt().unwrap()), Kind::Earlier);

    // What a crash may leave, with nothing in it, costs the VM nothing: an adoption asks just this. (A
    // directory can't stand in for it there: the kernel's has a list of processes, and goes even so.)
    let leaf = dir.path().join("cg/jkbase-app").join(&id);
    std::fs::create_dir_all(&leaf).unwrap();
    l.jail_is_clear(&id).unwrap();
    assert!(!leaf.exists());
    assert_eq!(Kind::of(&adopt().unwrap()), Kind::Earlier);
    // One with a cgroup below it can't be removed, though no process is in the leaf itself.
    std::fs::create_dir_all(leaf.join("held")).unwrap();
    std::fs::write(leaf.join("cgroup.procs"), "").unwrap();
    assert!(adopt().is_err(), "a jail of its name is in use");
    assert!(leaf.exists());
    // The other way round: the process in the jail is the one on record.
    let me = std::process::id();
    std::fs::write(leaf.join("cgroup.procs"), format!("{me}\n")).unwrap();
    assert_eq!(l.kind_of(&id, me).unwrap(), Some(Kind::Current));
    assert!(l.adopt(&id, "tap5", me, 1).is_err());
    std::fs::write(leaf.join("cgroup.procs"), "").unwrap();

    assert!(l.reap(&id).await.is_err(), "the jail stays");
    assert!(fc.wait().unwrap().code().is_none(), "the other was killed");
}

#[test]
fn leftovers_are_found_by_chroot_or_by_cgroup() {
    let dir = tempfile::tempdir().unwrap();
    let l = launcher(dir.path());
    for (id, cgroup, chroots) in PLACES {
        let role = split_vm_id(id).1;
        assert!(l.jails(role).unwrap().is_empty(), "{id}");
        for d in [
            format!("data/{chroots}/fc-1/a"),
            format!("data/{chroots}/fc-2/b"),
            format!("cg/{cgroup}/c"),
        ] {
            std::fs::create_dir_all(dir.path().join(d)).unwrap();
        }
        assert_eq!(l.jails(role).unwrap(), ["a", "b", "c"], "{id}");
    }
}

#[tokio::test]
async fn chroots_are_found_and_reaped_under_every_release() {
    for (id, _, chroots) in PLACES {
        let dir = tempfile::tempdir().unwrap();
        let l = launcher(dir.path());
        assert!(l.chroot_roots(id).unwrap().is_empty());
        let jails = dir.path().join("data").join(chroots);
        for d in ["old/shop", "old/b", "firecracker/shop"] {
            std::fs::create_dir_all(jails.join(d).join("root")).unwrap();
        }
        let mut roots = l.chroot_roots(id).unwrap();
        roots.sort();
        let want = ["firecracker/shop/root", "old/shop/root"].map(|d| jails.join(d));
        assert_eq!(roots, want);
        for (other, _, _) in PLACES.into_iter().filter(|(other, ..)| *other != id) {
            assert!(l.chroot_roots(other).unwrap().is_empty(), "{other}");
        }
        l.reap(id).await.unwrap();
        assert_eq!(l.jails(split_vm_id(id).1).unwrap(), ["b"]);
    }
}
