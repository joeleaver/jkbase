use super::*;
use jkbase_seal::Identity;

struct Fixture {
    dir: tempfile::TempDir,
    keeper: String,
    recovery: String,
}

const SECRET: &str = "very-secret-key-value";

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let creds = dir.path().join("s3.env");
    std::fs::write(
        &creds,
        format!("AWS_ACCESS_KEY_ID=AK\nAWS_SECRET_ACCESS_KEY={SECRET}\n"),
    )
    .unwrap();
    std::fs::set_permissions(&creds, std::fs::Permissions::from_mode(0o600)).unwrap();
    HostKey::create_file(&dir.path().join("host.key")).unwrap();
    Fixture {
        dir,
        keeper: Identity::generate().to_public().to_string(),
        recovery: Identity::generate().to_public().to_string(),
    }
}

impl Fixture {
    fn toml(&self, endpoint: &str, extra: &str) -> String {
        let d = self.dir.path().display();
        format!(
            "endpoint = \"{endpoint}\"\nregion = \"r\"\nbucket = \"b\"\n\
             credentials_file = \"{d}/s3.env\"\nhost_key_file = \"{d}/host.key\"\n\
             keeper_recipient = \"{}\"\nrecovery_recipient = \"{}\"\n\
             work_dir = \"{d}/work\"\n{extra}",
            self.keeper, self.recovery
        )
    }

    fn write(&self, body: &str, mode: u32) -> PathBuf {
        let p = self.dir.path().join("backup.toml");
        let _ = std::fs::remove_file(&p);
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
        p
    }

    fn load(&self, body: &str) -> Result<Setup> {
        load(&self.write(body, 0o600), "jkbase.app")
    }
}

#[test]
fn a_good_config_loads_and_makes_a_private_work_dir() {
    let f = fixture();
    let setup = f.load(&f.toml("https://s3.example.com", "")).unwrap();
    assert_eq!(setup.work_dir, f.dir.path().join("work"));
    let mode = std::fs::metadata(&setup.work_dir)
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o700);
    // Both classes parse; a repeat load over the existing work dir is fine.
    f.load(&f.toml("https://s3.example.com", "storage_class = \"standard\"\n"))
        .unwrap();
}

/// Off unless asked for; and a key or token that can't be right never starts, rather than turn
/// every report away later.
#[test]
fn the_keepers_reports_are_taken_only_with_a_sound_key() {
    let f = fixture();
    let with = |extra: &str| f.load(&f.toml("https://s3.example.com", extra));
    let off = with("").unwrap().reports;
    assert!(off.key.is_none() && off.watch_token_sha256.is_none());
    let key = jkbase_backup::report::ReportKey::generate().verifier();
    let hash = "ab".repeat(32);
    let item = jkbase_backup::ItemId::random();
    let on = with(&format!(
        "keeper_report_key = \"{key}\"\nwatch_token_sha256 = \"{hash}\"\n\
         set_aside_items = [\"{item}@77\"]\n"
    ));
    let on = on.unwrap().reports;
    assert!(on.key == Some(key.clone()));
    assert_eq!(on.dir, Path::new(KEEPER_REPORT_DIR));
    assert_eq!(
        (on.bucket.as_str(), on.watch_token_sha256),
        ("b", Some([0xab; 32]))
    );
    assert!(on.set_aside.into_iter().eq([(item, 77)]));
    for bad in [
        format!("set_aside_items = [\"{item}\"]\n"),
        "set_aside_items = [\"shop@77\"]\n".into(),
        "keeper_report_key = \"\"\n".to_string(),
        format!("keeper_report_key = \"{}\"\n", f.keeper),
        format!("keeper_report_key = \"{key}\"\nkeeper_report_dir = \"reports\"\n"),
        "keeper_report_dir = \"/x\"\n".into(),
        "watch_token_sha256 = \"the token itself\"\n".into(),
        format!("watch_token_sha256 = \"+a{}\"\n", &hash[2..]),
    ] {
        assert!(with(&bad).is_err(), "{bad}");
    }
}

#[test]
fn anything_off_fails_the_boot() {
    let f = fixture();
    let ok = "https://s3.example.com";
    let d = f.dir.path().display().to_string();
    let cases = [
        // Our own object store, or plain http.
        f.toml("https://storage.jkbase.app", ""),
        f.toml("https://x.storage.jkbase.app", ""),
        f.toml("http://s3.example.com", ""),
        // Unknown or misspelled keys, a bad class.
        f.toml(ok, "storage_klass = \"standard\"\n"),
        f.toml(ok, "storage_class = \"glacier\"\n"),
        // Relative paths.
        f.toml(ok, "").replace(&format!("{d}/work"), "work"),
        // Keys that aren't age post-quantum recipients, or the same key twice.
        f.toml(ok, "").replace(&f.keeper, "age1notakey"),
        f.toml(ok, "").replace(&f.keeper, &f.recovery),
        // A missing host key or credentials file.
        f.toml(ok, "").replace("host.key", "nope.key"),
        f.toml(ok, "").replace("s3.env", "nope.env"),
        String::new(),
    ];
    for body in cases {
        let err = format!("{:#}", f.load(&body).err().expect(&body));
        assert!(!err.contains(SECRET), "{err}");
    }
}

/// One limit for both buckets' senders, 5 MB/s unless the config says otherwise; nothing that
/// can't be meant is taken for one.
#[test]
fn the_read_limit_is_one_and_within_bounds() {
    let f = fixture();
    let creds = hourly_creds(&f, "h.env", "AK-H");
    let hourly = format!("[hourly]\nbucket = \"hourly\"\n{creds}");
    let with = |line: &str| f.load(&f.toml("https://s3.example.com", &format!("{line}\n{hourly}")));
    let setup = with("").unwrap();
    assert_eq!(setup.sender.read_limit().rate(), Some(5_000_000));
    for mb in [1, 1000] {
        let setup = with(&format!("read_limit_mb_per_s = {mb}")).unwrap();
        assert_eq!(setup.sender.read_limit().rate(), Some(mb * 1_000_000));
    }
    let hourly = setup.hourly.expect("configured");
    futures_util::FutureExt::now_or_never(hourly.read_limit().take(7)).expect("at once");
    assert_eq!(setup.sender.read_limit().taken(), 7, "one limit, shared");
    for bad in ["0", "1001", "5000000", "-1", "2.5", "\"5\"", "\"none\""] {
        let err = with(&format!("read_limit_mb_per_s = {bad}"))
            .err()
            .expect(bad);
        assert!(
            format!("{err:#}").contains("read_limit_mb_per_s"),
            "{bad}: {err:#}"
        );
    }
}

/// What a file's commits count: 4 MB unless the config says otherwise, 0 being off.
#[test]
fn the_file_charge_is_within_bounds() {
    let f = fixture();
    let with = |line: &str| f.load(&f.toml("https://s3.example.com", line));
    assert_eq!(with("").unwrap().file_charge, 4_000_000);
    for mb in [0, 1, 100] {
        let setup = with(&format!("file_charge_mb = {mb}")).unwrap();
        assert_eq!(setup.file_charge, mb * 1_000_000);
    }
    for bad in ["101", "4000000", "-1", "2.5", "\"4\"", "\"none\""] {
        let err = with(&format!("file_charge_mb = {bad}")).err().expect(bad);
        assert!(
            format!("{err:#}").contains("file_charge_mb"),
            "{bad}: {err:#}"
        );
    }
}

/// Data disks are left alone unless the config offers their backups: whoever hands over their
/// devices is told which, and the watch calls a disk late only then.
#[tokio::test]
async fn disk_backups_are_offered_only_if_the_config_says_so() {
    let f = fixture();
    let store = jkbase_control::store::Store::open(&f.dir.path().join("ctl.redb")).unwrap();
    let project = jkbase_control::store::Project {
        id: "p".into(),
        name: "p".into(),
        tenant_id: Some("t".into()),
        current_version: None,
        state: jkbase_control::store::ProjectState::Stopped,
        vm_ip: None,
        domains: Vec::new(),
        generation: None,
        offsite_backup: false,
    };
    store.create_project(&project).unwrap();
    let generation = store.project_generation("p").unwrap().unwrap();
    let price = jkbase_common::disk_backup::PRICING.micro_usd_per_gb_month;
    (store.set_disk_backup("p", &generation, Some(price))).unwrap();
    for (line, offered) in [
        ("", false),
        ("offer_disk_backups = false", false),
        ("offer_disk_backups = true", true),
    ] {
        let setup = f.load(&f.toml("https://s3.example.com", line)).unwrap();
        assert_eq!(setup.offer_disk_backups, offered);
        let (_, mut watch, handle) = crate::offsite::assemble(setup, &store);
        let devices = Arc::new(crate::offsite::disk_stand_in::NoDevices);
        assert_eq!(handle.offers_disks(), offered);
        assert_eq!(handle.serve_disks(devices), offered);
        let now = crate::offsite::now_unix();
        for days in [0, 3] {
            watch.look(now + days * 24 * 60 * 60).await;
        }
        let late = handle.board().get().problems;
        assert_eq!(late.iter().any(|p| p.kind == "disk"), offered);
    }
    let bad = f.load(&f.toml("https://s3.example.com", "offer_disk_backups = 1"));
    assert!(bad.is_err());
}

#[test]
fn a_config_or_secret_others_could_touch_is_refused() {
    let f = fixture();
    let body = f.toml("https://s3.example.com", "");
    for mode in [0o620, 0o602, 0o666] {
        assert!(
            load(&f.write(&body, mode), "jkbase.app").is_err(),
            "{mode:o}"
        );
    }
    assert!(
        load(&f.write(&body, 0o644), "jkbase.app").is_ok(),
        "readable is fine"
    );
    std::fs::set_permissions(
        f.dir.path().join("s3.env"),
        std::fs::Permissions::from_mode(0o640),
    )
    .unwrap();
    assert!(f.load(&body).is_err());
}

#[test]
fn the_work_dir_sweep_removes_our_leftovers() {
    let f = fixture();
    let work = f.dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    // A staged index copy, and the temp the engine builds one in, left by a crash.
    for name in [
        "control-store-abc.redb",
        ".tmpXYZ",
        "index-abc.redb",
        ".index-abc.redb.tmp-1-0",
    ] {
        std::fs::write(work.join(name), b"x").unwrap();
    }
    // Where a download was being checked, made as `verify_stream` makes it; one cut off sooner.
    let check = tempfile::TempDir::new_in(&work).unwrap().keep();
    std::fs::write(check.join("sealed"), b"x").unwrap();
    let _ = tempfile::TempDir::new_in(&work).unwrap().keep();
    f.load(&f.toml("https://s3.example.com", "")).unwrap();
    assert!(std::fs::read_dir(&work).unwrap().next().is_none());
}

/// Any other directory, or a link to one, is refused, and nothing is removed.
#[test]
fn the_work_dir_sweep_removes_no_other_directory() {
    type Make = fn(&Path, &Path);
    let cases: [(&str, Make); 6] = [
        ("no tempfile's name", |w, _| {
            std::fs::create_dir(w.join(".tmpAbC-12")).unwrap()
        }),
        ("deep", |w, _| {
            std::fs::create_dir_all(w.join(".tmpAbC123/deeper")).unwrap()
        }),
        ("a link in it", |w, away| {
            std::fs::create_dir(w.join(".tmpAbC123")).unwrap();
            std::os::unix::fs::symlink(away, w.join(".tmpAbC123/sealed")).unwrap();
        }),
        ("a link", |w, away| {
            std::os::unix::fs::symlink(away, w.join(".tmpAbC123")).unwrap()
        }),
        ("an index's name", |w, _| {
            std::fs::create_dir(w.join("index-a")).unwrap()
        }),
        ("another name", |w, _| {
            std::fs::create_dir(w.join("data")).unwrap()
        }),
    ];
    for (what, make) in cases {
        let f = fixture();
        let (work, away) = (f.dir.path().join("work"), f.dir.path().join("away"));
        for d in [&work, &away] {
            std::fs::create_dir(d).unwrap();
            std::fs::write(d.join(".tmpKept"), b"x").unwrap();
        }
        make(&work, &away);
        let e = f.load(&f.toml("https://s3.example.com", ""));
        assert!(e.is_err(), "{what}");
        assert!(work.join(".tmpKept").exists(), "{what}");
        assert!(away.join(".tmpKept").exists(), "{what}");
        assert_eq!(std::fs::read_dir(&work).unwrap().count(), 2, "{what}");
    }
}

/// Writes `name` as a second key pair, 0600, and returns the `[hourly]` section using it.
fn hourly_creds(f: &Fixture, name: &str, key_id: &str) -> String {
    let p = f.dir.path().join(name);
    std::fs::write(
        &p,
        format!("AWS_ACCESS_KEY_ID={key_id}\nAWS_SECRET_ACCESS_KEY={SECRET}\n"),
    )
    .unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
    format!("credentials_file = \"{}\"\n", p.display())
}

/// No `[hourly]`, no hourly sender; one with its own bucket and key is a Standard sender to
/// that bucket; the nightly bucket, the nightly key, or a relative path fails the boot.
#[test]
fn the_hourly_bucket_is_optional_and_its_own() {
    let f = fixture();
    let ok = "https://s3.example.com";
    assert!(f.load(&f.toml(ok, "")).unwrap().hourly.is_none());
    let own = hourly_creds(&f, "hourly.env", "AK-HOURLY");
    let setup = f
        .load(&f.toml(ok, &format!("[hourly]\nbucket = \"h\"\n{own}")))
        .unwrap();
    let hourly = setup.hourly.expect("an hourly sender");
    assert_eq!(hourly.bucket(), "h");
    assert_eq!(hourly.storage_class(), StorageClass::Standard);
    assert_eq!(setup.sender.bucket(), "b");
    // Another endpoint may reuse the bucket name.
    f.load(&f.toml(
        ok,
        &format!("[hourly]\nendpoint = \"https://other.example.com\"\nbucket = \"b\"\n{own}"),
    ))
    .unwrap();
    let same_key = hourly_creds(&f, "same.env", "AK");
    for bad in [
        format!("[hourly]\nbucket = \"b\"\n{own}"),
        format!("[hourly]\nbucket = \"h\"\n{same_key}"),
        "[hourly]\nbucket = \"h\"\ncredentials_file = \"hourly.env\"\n".to_string(),
        format!("[hourly]\nbucket = \"h\"\nstorage_class = \"standard\"\n{own}"),
    ] {
        assert!(f.load(&f.toml(ok, &bad)).is_err(), "{bad}");
    }
    // The nightly bucket however its endpoint is spelt.
    for endpoint in ["HTTPS://S3.Example.COM/", "https://s3.example.com:443"] {
        let bad = format!("[hourly]\nendpoint = \"{endpoint}\"\nbucket = \"B\"\n{own}");
        let e = f.load(&f.toml(ok, &bad)).err().expect(endpoint);
        assert!(
            format!("{e:#}").contains("must not be the nightly one"),
            "{e:#}"
        );
    }
}

#[test]
fn a_work_dir_holding_anything_else_is_refused_untouched() {
    let f = fixture();
    let work = f.dir.path().join("work");
    for foreign in ["keep.txt", ".tmpdir"] {
        let _ = std::fs::remove_dir_all(&work);
        std::fs::create_dir_all(&work).unwrap();
        std::fs::set_permissions(&work, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(work.join(".tmpXYZ"), b"x").unwrap();
        if foreign == ".tmpdir" {
            std::fs::create_dir(work.join(foreign)).unwrap();
        } else {
            std::fs::write(work.join(foreign), b"x").unwrap();
        }
        let err = f.load(&f.toml("https://s3.example.com", "")).err().unwrap();
        assert!(format!("{err:#}").contains("didn't make"), "{err:#}");
        let mut left: Vec<_> = std::fs::read_dir(&work)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        let mut want = vec![".tmpXYZ".to_string(), foreign.to_string()];
        want.sort();
        assert_eq!(left, want, "nothing swept");
        let mode = std::fs::metadata(&work).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755, "not chmodded");
    }
}

/// `start` hands out the very keys it loaded: the host key unwraps what the file's key wraps,
/// and the recovery recipient is the configured one. No config, no keys.
#[test]
fn start_shares_the_loaded_keys_and_none_without_a_config() {
    use crate::offsite::start;
    use jkbase_seal::{DataKey, DataKeyId, ObjectId, wrap};

    let store_dir = tempfile::tempdir().unwrap();
    let store = jkbase_control::store::Store::open(&store_dir.path().join("c.redb")).unwrap();
    assert!(start(None, "jkbase.app", &store).unwrap().is_none());

    let f = fixture();
    let path = f.write(&f.toml("https://s3.example.com", ""), 0o600);
    let offsite = start(Some(&path), "jkbase.app", &store).unwrap().unwrap();
    let keys = offsite.keys();
    assert_eq!(keys.recovery.to_string(), f.recovery);
    let on_disk = HostKey::load(&f.dir.path().join("host.key")).unwrap();
    let id = DataKeyId::random();
    let ctx = wrap::KeyContext {
        project_id: "p",
        project_generation: "g",
        key_id: &id,
    };
    let key = DataKey::generate();
    let unwrapped = wrap::from_host(&keys.host_key, &wrap::for_host(&on_disk, &key, ctx), ctx)
        .expect("the shared host key is the one in host_key_file");
    let obj = ObjectId::random();
    assert!(unwrapped.object_key(&obj) == key.object_key(&obj));
    // The worker seals with the very keys the handle hands out: one load, one copy.
    let (worker, _, handle) = crate::offsite::assemble(load(&path, "jkbase.app").unwrap(), &store);
    assert!(Arc::ptr_eq(worker.keys(), handle.keys()));
}
