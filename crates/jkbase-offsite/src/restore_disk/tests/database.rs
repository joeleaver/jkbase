//! What `restore-db` makes of a database that was on the app's disk.

use super::super::super::restore::cli::utc;
use super::super::super::worker::DbCopy;
use super::*;
use jkbase_seal::HostKey;
use sha2::Digest;

const NEWEST: [&str; 3] = ["--project", P, "--newest"];
const PASSED: &str = "Project shop: passed over, its database came back with its app's disk";
const PLACED: &str = "Project shop: placed as backup ";

/// Copy the database `project` has, one it was just deployed with if it had none.
async fn copy_database(o: &Old, project: &str) {
    o.r.store.set_deployed_tier(project, "colocated").unwrap();
    let db = o.r.store.db_incarnation(project).unwrap().unwrap();
    let tar = o.r.dir.path().join("db.tar");
    std::fs::write(&tar, project).unwrap();
    let job = DbCopy {
        backup_id: "b".into(),
        project_id: project.into(),
        generation: db.project_generation,
        db_incarnation: db.incarnation,
        tar,
        tar_sha256: format!("{:x}", sha2::Sha256::digest(project)),
        taken_unix: now_unix(),
    };
    assert!(o.r.worker.send_db_copy(&job).await.unwrap());
}

/// What `restore-control` does to the store at `at`, whose host key is `key`.
fn move_in(control: &Store, recovery: &Identity, key: &Path) {
    let host = || Ok(HostKey::load(key)?);
    control.move_to_new_host(recovery, host).unwrap();
}

fn lose(o: Old) -> New {
    let l = o.lose();
    move_in(&l.control(), &l.recovery, &l.at("host.key"));
    l
}

impl New {
    async fn db(&self, args: &[&str]) -> String {
        let stop = Interrupt::default();
        let r = self.command("restore-db", args, None, &stop).await;
        assert_eq!((r.code, r.err.as_str()), (0, ""), "{}", r.out);
        r.out
    }

    fn backups(&self, project: &str) -> usize {
        self.control().list_db_backups(project).unwrap().len()
    }

    fn database_copy(&self, project: &str) -> BackupCopy {
        let control = self.control();
        let items = control.list_backup_items(project).unwrap();
        let mut of = items.iter().filter(|(_, i)| i.kind == ItemKind::Database);
        let (id, _) = of.next().unwrap();
        control.list_backup_copies(id).unwrap().remove(0)
    }
}

/// P's database and disk were copied, and its disk is back.
async fn disk_is_back() -> New {
    let o = old().await;
    copy_database(&o, P).await;
    o.copy(P, 1).await;
    let l = lose(o);
    l.done(&NEWEST).await;
    l
}

#[tokio::test]
async fn it_is_passed_over_but_to_be_had() {
    let o = old().await;
    for p in [P, OTHER] {
        copy_database(&o, p).await;
        o.copy(p, 1).await;
    }
    let l = lose(o);
    // Before any disk is back, both are to be brought back.
    assert!(!l.db(&[]).await.contains("back with"));
    l.done(&NEWEST).await;
    let disk = utc(l.mark(P).unwrap().taken_unix);
    let own = utc(l.database_copy(P).taken_unix);
    assert_ne!(disk, own);

    let out = l.db(&[]).await;
    let line =
        format!("\n  {P}  (back with its app's disk, as it was {disk}: --all passes over it)");
    assert!(out.contains(&line), "{out}");
    assert!(out.contains(&format!("\n  {OTHER}\n")), "{out}");
    let out = l.db(&["--project", P]).await;
    assert!(out.contains("The database it LOST is back"), "{out}");
    assert!(out.contains(&disk), "{out}");
    let out = l.db(&["--project", OTHER]).await;
    assert!(!out.contains("is back"), "{out}");

    let out = l.db(&["--all"]).await;
    assert!(out.contains(PASSED), "{out}");
    assert!(out.contains(&disk) && out.contains(&own), "{out}");
    assert!(!out.contains("NEWER"), "{out}");
    assert_eq!((l.backups(P), l.backups(OTHER)), (0, 1));

    // What it says to run, but for what `command` adds itself.
    let line = out.lines().find(|l| l.contains(" --record ")).unwrap();
    let (_, typed) = line.split_once(" --project ").unwrap();
    let typed: Vec<_> = ["--project"].into_iter().chain(typed.split(' ')).collect();
    let out = l.db(&typed).await;
    assert!(out.starts_with("WARNING: project shop's database"), "{out}");
    assert!(out.contains(&disk) && out.contains(&own), "{out}");
    assert!(out.contains(PLACED), "{out}");
    assert_eq!(l.backups(P), 1);
    let out = l.db(&["--project", OTHER, "--newest"]).await;
    assert!(!out.contains("WARNING"), "{out}");
}

/// Nothing is left to bring back: that is no error, and the same again.
#[tokio::test]
async fn all_when_every_database_is_back() {
    let l = disk_is_back().await;
    for _ in 0..2 {
        let out = l.db(&["--all"]).await;
        assert!(out.contains(PASSED), "{out}");
        assert!(out.ends_with("No other project lost a database there are copies of.\n"));
        assert_eq!(l.backups(P), 0);
    }
}

/// The app ran on it: the database is still the one that came back.
#[tokio::test]
async fn a_disk_that_was_used_since() {
    let l = disk_is_back().await;
    let f = File::options().write(true).open(l.disk(P)).unwrap();
    f.write_all_at(b"written since", 0).unwrap();
    drop(f);
    let out = l.db(&["--all"]).await;
    assert!(out.contains(PASSED) && l.backups(P) == 0, "{out}");
}

/// In doubt it is placed, which changes nothing by itself.
#[tokio::test]
async fn whatever_leaves_a_doubt() {
    type Change = fn(&New);
    let doubts: [(&str, Change); 5] = [
        ("a database on a disk of its own", |l| {
            l.control().set_deployed_tier(P, "dedicated").unwrap();
        }),
        ("another disk there", |l| {
            let new = l.at("another");
            std::fs::copy(l.disk(P), &new).unwrap();
            std::fs::rename(new, l.disk(P)).unwrap();
        }),
        ("no disk there", |l| {
            std::fs::remove_file(l.disk(P)).unwrap();
        }),
        ("no mark that can be read", |l| {
            let mark = l.places(P).mark;
            std::fs::remove_file(&mark).unwrap();
            std::fs::create_dir(mark).unwrap();
        }),
        ("a disk copy found bad", |l| {
            let c = l.copies(P).remove(0).record;
            let now = now_unix();
            (l.control())
                .record_copy_verdict(&c.name, &c.version_id, false, now)
                .unwrap();
        }),
    ];
    for (what, change) in doubts {
        let l = disk_is_back().await;
        change(&l);
        let out = l.db(&["--all"]).await;
        assert!(out.contains(PLACED), "{what}: {out}");
        assert!(!out.contains(PASSED), "{what}: {out}");
        assert_eq!(l.backups(P), 1, "{what}");
        let out = l.db(&NEWEST).await;
        assert!(!out.contains("WARNING"), "{what}: {out}");
    }
}

/// The disk is of the project before this one of its name, and so is the database.
#[tokio::test]
async fn a_project_made_again() {
    let l = disk_is_back().await;
    {
        let control = l.control();
        let mut p = control.get_project(P).unwrap().unwrap();
        control.delete_project(P).unwrap();
        p.generation = None;
        control.create_project(&p).unwrap();
        control.set_deployed_tier(P, "colocated").unwrap();
    }
    assert!(!l.db(&["--all"]).await.contains(PASSED));
    let out = l.db(&["--project", P]).await;
    assert!(out.contains("of a deleted project"), "{out}");
    assert!(!out.contains("is back"), "{out}");
}

/// The disk may be from before the database: then it isn't on it.
#[tokio::test]
async fn a_database_newer_than_the_disk_copy() {
    let o = old().await;
    o.copy(P, 1).await;
    next_second();
    copy_database(&o, P).await;
    let l = lose(o);
    l.done(&NEWEST).await;
    let out = l.db(&["--all"]).await;
    assert!(out.contains(PLACED) && !out.contains(PASSED), "{out}");
}

/// It was copied again after the disk was: still passed over, but that is said.
#[tokio::test]
async fn a_database_copy_newer_than_the_disk_copy() {
    let o = old().await;
    copy_database(&o, P).await;
    o.copy(P, 1).await;
    next_second();
    copy_database(&o, P).await;
    let l = lose(o);
    l.done(&NEWEST).await;
    let out = l.db(&["--all"]).await;
    assert!(out.contains(PASSED), "{out}");
    let newer = "That copy is NEWER than the disk's, by 0 min: what the app wrote to its database";
    assert!(out.contains(newer), "{out}");
}

/// The disk has the later of the two; which is wanted, only the operator knows.
#[tokio::test]
async fn one_of_two_lost_databases() {
    let o = old().await;
    copy_database(&o, P).await;
    let key = o.r.dir.path().join("host.key");
    move_in(&o.r.store, &o.r.recovery, &key);
    next_second();
    copy_database(&o, P).await;
    o.copy(P, 1).await;
    let l = lose(o);
    l.done(&NEWEST).await;
    let stop = Interrupt::default();
    let r = l.command("restore-db", &["--all"], None, &stop).await;
    assert_eq!(r.code, 1);
    assert!(r.err.contains("copies of 2 databases"), "{}", r.err);
    assert!(!r.out.contains(PASSED), "{}", r.out);
    let out = l.db(&[]).await;
    assert!(!out.contains("passes over"), "{out}");

    // Only the one on the disk is warned of.
    let list = l.db(&["--project", P]).await;
    let record = |n: usize| list.lines().nth(n).unwrap().split(' ').next().unwrap();
    for (n, warned) in [(0, false), (1, true)] {
        let args = ["--project", P, "--record", record(n)];
        assert_eq!(l.db(&args).await.contains("WARNING"), warned, "{n}");
    }
}
