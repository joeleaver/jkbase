//! Real copies, good and damaged, opened in real microVMs, and guests that misbehave.
//! `tools/keeper-check-onbox.sh` sets it up and runs it: needs KVM and systemd.

use super::*;
use crate::checker::Checker;
use jkbase_control::store::{Project, ProjectState, TenantQuotaLimits};
use jkbase_control::store::{Store, stamp_snapshot};
use jkbase_objectstore::{ObjectStore, SentSegment};
use jkbase_seal::ObjectId;
use redb::{Database, TableDefinition};
use std::net::TcpStream;
use std::process::{Child, Stdio};

#[path = "vm_onbox_disks.rs"]
mod disks;
#[path = "vm_onbox_mail.rs"]
mod mail;

struct Bench {
    dir: PathBuf,
    /// Whether the checks asked for read everything.
    full: bool,
    /// Of the VM.
    mem_mib: u32,
    failed: Vec<String>,
}

#[derive(Clone)]
struct Sample {
    kind: CopyKind,
    main: PathBuf,
    parts: Vec<Part>,
    seq: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Want {
    Good,
    /// Good, in words with this among them.
    Says(&'static str),
    Bad(&'static str),
    Unsure(&'static str),
}

impl Bench {
    /// Open `c` in the VM of unit `unit`, and compare.
    async fn check(
        &mut self,
        what: &str,
        unit: &str,
        c: &Sample,
        want: Want,
        secs: u64,
    ) -> Outcome {
        let checker = VmChecker {
            socket: self.dir.join(format!("{unit}.sock")),
            mem_mib: self.mem_mib,
            keep_free: 0,
        };
        // Only a disk's check writes to its copy, which may be larger than there is memory for.
        let disk = matches!(c.kind, CopyKind::Item(ItemKind::Disk | ItemKind::Mail));
        let read = || (!disk).then(|| std::fs::read(&c.main).unwrap());
        let before = read();
        let files = CopyFiles {
            full: self.full,
            kind: c.kind,
            main: &c.main,
            parts: &c.parts,
            index_seq: c.seq,
        };
        let t = Instant::now();
        let got = checker.check(files, Duration::from_secs(secs)).await;
        let ok = match (&got, want) {
            (Outcome::Good(_), Want::Good) => true,
            (Outcome::Good(g), Want::Says(what)) => g.what.contains(what),
            (Outcome::Bad(w), Want::Bad(why)) => w.contains(why),
            (Outcome::CouldNotTell(w) | Outcome::TookTooLong(w), Want::Unsure(why)) => {
                w.contains(why)
            }
            _ => false,
        };
        println!(
            "{} {what:<44} {:6.1} s  {got:?}",
            if ok { "ok  " } else { "FAIL" },
            t.elapsed().as_secs_f64()
        );
        let same = read() == before;
        if !ok || !same {
            self.failed.push(format!(
                "{what}: {got:?}, wanted {want:?}; unchanged: {same}"
            ));
        }
        got
    }

    /// A changed duplicate of `c`.
    fn harmed(&self, c: &Sample, harm: impl FnOnce(&Path)) -> Sample {
        let main = self.dir.join("work/harmed");
        let _ = std::fs::remove_file(&main);
        std::fs::copy(&c.main, &main).unwrap();
        std::fs::set_permissions(&main, Permissions::from_mode(0o600)).unwrap();
        harm(&main);
        Sample { main, ..c.clone() }
    }
}

fn env(name: &str, or: u64) -> u64 {
    std::env::var(name).map_or(or, |v| v.parse().unwrap())
}

/// Turn one bit of the first place `what` stands in the file.
fn flip(at: &Path, what: &[u8]) {
    let mut b = std::fs::read(at).unwrap();
    let i = b.windows(what.len()).position(|w| w == what);
    b[i.expect("the bytes to harm")] ^= 1;
    std::fs::write(at, b).unwrap();
}

fn cut(at: &Path, to: u64) {
    File::options()
        .write(true)
        .open(at)
        .unwrap()
        .set_len(to)
        .unwrap();
}

fn len(at: &Path) -> u64 {
    std::fs::metadata(at).unwrap().len()
}

/// Where the stores copies are made of live: in memory, as they sync every write.
fn live(dir: &Path) -> PathBuf {
    std::env::var_os("KEEPER_ONBOX_LIVE").map_or(dir.join("live"), PathBuf::from)
}

fn control(dir: &Path) -> Sample {
    let store = Store::open(&dir.join("control-live")).unwrap();
    let room = |q| TenantQuotaLimits {
        projects_max: 50,
        ..q
    };
    store.update_tenant_quota("nobody", room).unwrap();
    for i in 0..50 {
        let project = Project {
            id: format!("made-up-{i}"),
            name: format!("made-up-{i}"),
            tenant_id: Some("nobody".into()),
            current_version: None,
            state: ProjectState::Stopped,
            vm_ip: None,
            domains: vec![],
            generation: None,
        };
        store.create_project(&project).unwrap();
    }
    let main = dir.join("work/control");
    store.snapshot_to(&main).unwrap();
    stamp_snapshot(&main, 1).unwrap();
    Sample {
        kind: CopyKind::ControlStore,
        main,
        parts: vec![],
        seq: None,
    }
}

async fn index(dir: &Path, objects: u64, longer: usize, batches: usize) -> Sample {
    let live = live(dir).join(format!("index-{objects}"));
    let s = ObjectStore::open(&live).unwrap();
    s.create_bucket("made-up").await.unwrap();
    let mut parts = Vec::new();
    let longer = "x".repeat(longer);
    for i in 0..objects {
        let body = vec![b'x'; 1 + i as usize % 300];
        let key = format!("a/made-up/key/{i:08}{longer}");
        s.put_object("made-up", &key, &body[..], "text/plain", None)
            .await
            .unwrap();
    }
    for _ in 0..batches {
        let jobs = s.next_backup_batch(1000).await.unwrap();
        for job in jobs {
            for seg in &job.segments {
                let id = ObjectId::from_bytes((parts.len() as u128 + 1).to_be_bytes());
                let sent = SentSegment {
                    file_id: id.to_hex(),
                    version_id: format!("v-{}", parts.len() + 1),
                    sealed_size: seg.size + 40,
                    sealed_sha256: "00".repeat(32),
                    inner_size: seg.size + 8,
                    encoding: "none".into(),
                    data_size: seg.size,
                    data_sha256: "11".repeat(32),
                    list: None,
                };
                parts.push(Part {
                    id,
                    facts: sent.facts().digest(),
                });
                s.begin_segment_send(&job, &seg.id, &sent.file_id, sent.sealed_size)
                    .await
                    .unwrap();
                let md5 = s
                    .local_md5(seg, &jkbase_objectstore::ReadLimit::none())
                    .await
                    .unwrap();
                s.finish_segment_send(&seg.id, &sent, md5).await.unwrap();
            }
            s.mark_sent(&job).await.unwrap();
        }
    }
    let main = dir.join(format!("work/index-{objects}"));
    let view = s.backup_snapshot(&main).await.unwrap();
    assert_eq!(view.parts, parts.len() as u64);
    Sample {
        kind: CopyKind::Item(ItemKind::Files),
        main,
        parts,
        seq: Some(view.seq),
    }
}

/// The engine itself, on this machine, with data made up here.
struct Engine(Child, u16);

impl Drop for Engine {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Engine {
    fn start(dir: &Path) -> Self {
        let free = || {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let (http, tcp) = (free(), free());
        std::fs::create_dir_all(dir).unwrap();
        let schema = dir.join("made-up.rhype");
        std::fs::write(
            &schema,
            "type Post {\n    title: String\n    body: String\n}\n",
        )
        .unwrap();
        let child = Command::new(std::env::var("KEEPER_ONBOX_ENGINE").unwrap())
            .arg("--data-dir")
            .arg(dir.join("data"))
            .arg("--schema")
            .arg(&schema)
            .args(["--listen", &format!("127.0.0.1:{http}")])
            .args(["--tcp-listen", &format!("127.0.0.1:{tcp}")])
            .env("RHYPEDB_ADMIN_TOKEN", "made-up")
            .stdout(Stdio::null())
            .stderr(File::create(dir.join("log")).unwrap())
            .spawn()
            .unwrap();
        let mut e = Self(child, http);
        while TcpStream::connect(("127.0.0.1", http)).is_err() {
            assert!(e.0.try_wait().unwrap().is_none(), "the engine stopped");
            std::thread::sleep(Duration::from_millis(50));
        }
        e
    }

    fn ask(&self, method: &str, path: &str, body: &str) -> Vec<u8> {
        let mut s = TcpStream::connect(("127.0.0.1", self.1)).unwrap();
        write!(
            s,
            "{method} {path} HTTP/1.0\r\nHost: localhost\r\nAuthorization: Bearer made-up\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut all = Vec::new();
        s.read_to_end(&mut all).unwrap();
        assert!(
            all.starts_with(b"HTTP/1.0 200"),
            "{path}: {}",
            String::from_utf8_lossy(&all[..200.min(all.len())])
        );
        let end = all.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        all.split_off(end + 4)
    }
}

fn database(dir: &Path, posts: u64, body: usize) -> Sample {
    let e = Engine::start(&live(dir).join(format!("db-{posts}")));
    let post = |i: u64| {
        let q = format!(
            "Post.create({{ title: \"made up {i:08}\", body: \"{}\" }})",
            format!("{:x}", (i as u128 + 7).pow(5)).repeat(body / 16)
        );
        let said = e.ask(
            "POST",
            "/query",
            &serde_json::json!({"query": q}).to_string(),
        );
        assert!(!said.windows(9).any(|w| w == b"\"error\":\""), "{said:?}");
    };
    (0..posts).for_each(post);
    e.ask("POST", "/admin/compact", "");
    (posts..posts + 20).for_each(post);
    let main = dir.join(format!("work/db-{posts}"));
    std::fs::write(&main, e.ask("GET", "/admin/backup/stream", "")).unwrap();
    Sample {
        kind: CopyKind::Item(ItemKind::Database),
        main,
        parts: vec![],
        seq: None,
    }
}

/// A manifest whose `key` is `by` higher.
fn more(manifest: &[u8], key: &str, by: u64) -> Vec<u8> {
    let mut v: serde_json::Value = serde_json::from_slice(manifest).unwrap();
    v[key] = (v[key].as_u64().unwrap() + by).into();
    v.to_string().into_bytes()
}

/// Take the tar apart, let `change` have each file, and put it together again.
fn retar(at: &Path, mut change: impl FnMut(&str, Vec<u8>) -> Option<Vec<u8>>) {
    let bytes = std::fs::read(at).unwrap();
    let mut out = tar::Builder::new(Vec::new());
    for e in tar::Archive::new(&bytes[..]).entries().unwrap() {
        let mut e = e.unwrap();
        let mut h = e.header().clone();
        let path = e.path().unwrap().into_owned();
        if !h.entry_type().is_file() {
            out.append_data(&mut h, &path, &[][..]).unwrap();
            continue;
        }
        let mut b = Vec::new();
        e.read_to_end(&mut b).unwrap();
        if let Some(b) = change(path.to_str().unwrap().trim_start_matches("./"), b) {
            h.set_size(b.len() as u64);
            out.append_data(&mut h, &path, &b[..]).unwrap();
        }
    }
    std::fs::write(at, out.into_inner().unwrap()).unwrap();
}

const DAY: u64 = 3600;

async fn control_cases(b: &mut Bench) {
    use Want::*;
    let c = control(&b.dir);
    b.check("control store", "real", &c, Good, DAY).await;
    let h = b.harmed(&c, |p| flip(p, b"made-up-3"));
    b.check("  a flipped bit", "real", &h, Bad(""), DAY).await;
    let h = b.harmed(&c, |p| cut(p, len(p) / 2 / 4096 * 4096));
    b.check("  cut in half", "real", &h, Bad(""), DAY).await;
    let h = b.harmed(&c, |p| {
        let w = Database::open(p).unwrap().begin_write().unwrap();
        w.delete_table(TableDefinition::<&str, &[u8]>::new("projects"))
            .unwrap();
        w.commit().unwrap();
    });
    b.check("  a table missing", "real", &h, Bad("projects"), DAY)
        .await;
    let h = b.harmed(&c, |p| {
        let w = Database::open(p).unwrap().begin_write().unwrap();
        w.open_table(TableDefinition::<&str, u64>::new("from_later"))
            .unwrap();
        w.commit().unwrap();
    });
    b.check("  a newer server's", "real", &h, Unsure("from_later"), DAY)
        .await;
}

async fn index_cases(b: &mut Bench) {
    use Want::*;
    const META: TableDefinition<&str, u64> = TableDefinition::new("meta");
    let c = index(&b.dir, 300, 0, 1).await;
    b.check("files index", "real", &c, Good, DAY).await;
    let layout = |v: u64| {
        move |p: &Path| {
            let w = Database::open(p).unwrap().begin_write().unwrap();
            w.open_table(META).unwrap().insert("layout", v).unwrap();
            w.commit().unwrap();
        }
    };
    for (v, want) in [
        (4, Good),
        (5, Good),
        (6, Good),
        (3, Bad("layout")),
        (7, Unsure("newer")),
    ] {
        let h = b.harmed(&c, layout(v));
        b.check(&format!("  layout {v}"), "real", &h, want, DAY)
            .await;
    }
    let h = b.harmed(&c, |p| flip(p, b"key/00000150"));
    b.check("  a flipped bit", "real", &h, Bad(""), DAY).await;
    let h = b.harmed(&c, |p| cut(p, len(p) / 2 / 4096 * 4096));
    b.check("  cut in half", "real", &h, Bad(""), DAY).await;
    let mut h = c.clone();
    h.parts.remove(100);
    b.check("  a part missing", "real", &h, Bad("lacks"), DAY)
        .await;
    let mut h = c.clone();
    h.parts[100].facts[0] ^= 1;
    b.check(
        "  a part listed otherwise",
        "real",
        &h,
        Bad("disagree"),
        DAY,
    )
    .await;
    let mut h = c.clone();
    h.seq = h.seq.map(|s| s + 1);
    b.check(
        "  an older index than its record says",
        "real",
        &h,
        Bad("record says"),
        DAY,
    )
    .await;
}

async fn database_cases(b: &mut Bench) {
    use Want::*;
    let c = database(&b.dir, 3000, 1024);
    b.check("database", "real", &c, Good, DAY).await;
    b.check("  its disk capped", "capped", &c, Good, DAY).await;
    // The engine writes its log out before a backup, so little is left in it to harm: a record
    // that makes no sense at its end is what a torn one looks like.
    let torn = [0xa5; 300];
    let h = b.harmed(&c, |p| {
        retar(p, |n, mut f| match n {
            "wal.log" => {
                f.extend(torn);
                Some(f)
            }
            "MANIFEST.json" => Some(more(&f, "wal_bytes", torn.len() as u64)),
            _ => Some(f),
        })
    });
    b.check("  a damaged log", "real", &h, Bad("log is damaged"), DAY)
        .await;
    let h = b.harmed(&c, |p| {
        retar(p, |n, mut f| {
            if n.ends_with(".sst") {
                let i = f.len() - 20;
                f[i] ^= 0x40;
            }
            Some(f)
        })
    });
    b.check(
        "  a flipped bit in a table's footer",
        "real",
        &h,
        Bad(""),
        DAY,
    )
    .await;
    let h = b.harmed(&c, |p| cut(p, len(p) / 2 / 512 * 512));
    b.check("  cut in half", "real", &h, Bad("archive"), DAY)
        .await;
    let h = b.harmed(&c, |p| retar(p, |n, f| (!n.ends_with(".sst")).then_some(f)));
    b.check("  a table missing", "real", &h, Bad("it lacks sst/"), DAY)
        .await;
    let h = b.harmed(&c, |p| {
        retar(p, |n, f| match n {
            "MANIFEST.json" => Some(more(&f, "max_version", 1000)),
            _ => Some(f),
        })
    });
    b.check("  writes missing", "real", &h, Bad("lost writes"), DAY)
        .await;
    b.check(
        "  an engine too old for it",
        "old-engine",
        &c,
        Unsure("too old"),
        DAY,
    )
    .await;
    b.check(
        "  no engine on this host",
        "no-engine",
        &c,
        Unsure("platform.json"),
        DAY,
    )
    .await;
}

/// Guests that are the tenant's: each gets a good copy, and none may do more than be wrong
/// about it.
async fn hostile_cases(b: &mut Bench) {
    use Want::*;
    let c = control(&b.dir.join("hostile/two"));
    b.check("guest hangs", "hang", &c, Unsure("over 5 s"), 5)
        .await;
    b.check(
        "guest floods its console",
        "flood",
        &c,
        Unsure("over 5 s"),
        5,
    )
    .await;
    b.check("guest exits at once", "early", &c, Unsure("no answer"), DAY)
        .await;
    b.check(
        "guest answers rubbish",
        "rubbish",
        &c,
        Unsure("no answer"),
        DAY,
    )
    .await;
    // It calls its copy good after trying to write every drive, past their ends too: a lie
    // about itself is all it can do. `check` sees that the copy didn't change.
    b.check("guest lies", "lie", &c, Good, DAY).await;
    b.check("no VM", "nobody", &c, Unsure("socket"), DAY).await;
    b.check("the next copy", "real", &c, Good, DAY).await;
}

#[tokio::test]
#[ignore = "tools/keeper-check-onbox.sh runs it"]
async fn copies_are_judged_in_a_real_vm() {
    let dir = PathBuf::from(std::env::var("KEEPER_ONBOX").unwrap());
    std::fs::create_dir_all(dir.join("work")).unwrap();
    std::fs::create_dir_all(dir.join("hostile/work")).unwrap();
    std::fs::create_dir_all(dir.join("hostile/two/work")).unwrap();
    let mut b = Bench {
        dir,
        full: true,
        mem_mib: env("KEEPER_ONBOX_MEM", 2048) as u32,
        failed: vec![],
    };
    let c = control(&b.dir.join("hostile"));
    // tools/keeper-check-guests.c, PROBE, in the starter's place.
    b.check(
        "nothing of the host in the unit",
        "probe",
        &c,
        Want::Unsure("inside: nothing"),
        DAY,
    )
    .await;
    b.check(
        "  and a look that would see it",
        "probe-host",
        &c,
        Want::Unsure("/etc/passwd"),
        DAY,
    )
    .await;
    control_cases(&mut b).await;
    index_cases(&mut b).await;
    database_cases(&mut b).await;
    disks::cases(&mut b).await;
    mail::cases(&mut b).await;
    hostile_cases(&mut b).await;
    let left = std::fs::read_dir(b.dir.join("work")).unwrap();
    let left = left.filter(|e| e.as_ref().unwrap().path().is_dir()).count();
    assert_eq!(left, 0, "scratch left behind");
    assert!(b.failed.is_empty(), "{:#?}", b.failed);
}

/// Only the mail VMs' disks, for work on their check.
#[tokio::test]
#[ignore = "tools/keeper-check-onbox.sh --mail runs it"]
async fn mail_copies_are_judged_in_a_real_vm() {
    let dir = PathBuf::from(std::env::var("KEEPER_ONBOX").unwrap());
    std::fs::create_dir_all(dir.join("work")).unwrap();
    let mut b = Bench {
        dir,
        full: true,
        mem_mib: env("KEEPER_ONBOX_MEM", 2048) as u32,
        failed: vec![],
    };
    mail::cases(&mut b).await;
    assert!(b.failed.is_empty(), "{:#?}", b.failed);
}

/// A large mailbox; `KEEPER_ONBOX_MEM` says in how much memory.
#[tokio::test]
#[ignore = "tools/keeper-check-onbox.sh --measure-mail runs it"]
async fn what_a_large_mailbox_costs() {
    let dir = PathBuf::from(std::env::var("KEEPER_ONBOX").unwrap());
    std::fs::create_dir_all(dir.join("work")).unwrap();
    let mut b = Bench {
        dir,
        full: true,
        mem_mib: env("KEEPER_ONBOX_MEM", 2048) as u32,
        failed: vec![],
    };
    mail::large(&mut b).await;
    assert!(b.failed.is_empty(), "{:#?}", b.failed);
}

/// What a big one costs; the unit's own accounting has the memory and the CPU.
#[tokio::test]
#[ignore = "tools/keeper-check-onbox.sh --measure runs it"]
async fn what_a_large_copy_costs() {
    let dir = PathBuf::from(std::env::var("KEEPER_ONBOX").unwrap());
    std::fs::create_dir_all(dir.join("work")).unwrap();
    let ix = index(&dir, env("KEEPER_ONBOX_OBJECTS", 200_000), 990, 5).await;
    let db = database(&dir, env("KEEPER_ONBOX_POSTS", 60_000), 8192);
    let mut b = Bench {
        dir,
        full: true,
        mem_mib: env("KEEPER_ONBOX_MEM", 2048) as u32,
        failed: vec![],
    };
    for (what, c) in [("a large index", ix), ("a large database", db)] {
        println!("{what}: {} MiB", len(&c.main) >> 20);
        b.check(what, "real", &c, Want::Good, DAY).await;
        // From the disk, at no more than the cap a spinning one gets.
        let f = File::open(&c.main).unwrap();
        f.sync_all().unwrap();
        // SAFETY: a descriptor `f` keeps open; no memory is passed.
        let r = unsafe { libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
        assert_eq!(r, 0);
        b.check("  its disk capped", "capped", &c, Want::Good, DAY)
            .await;
    }
    assert!(b.failed.is_empty(), "{:#?}", b.failed);
}
