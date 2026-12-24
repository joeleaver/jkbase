use super::*;

pub fn why(r: Result<(), Stop>) -> (&'static str, String) {
    match r {
        Ok(()) => ("good", String::new()),
        Err(Stop::Bad(w)) => ("bad", w),
        Err(Stop::CouldNotTell(w)) => ("could not tell", w),
    }
}

fn tar_of(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    for (name, bytes) in files {
        let mut h = tar::Header::new_gnu();
        h.set_size(bytes.len() as u64);
        h.set_mode(0o600);
        b.append_data(&mut h, name, *bytes).unwrap();
    }
    b.into_inner().unwrap()
}

const MANIFEST: &[u8] = br#"{"format":"rhypedb-physical-backup-v1","max_version":7,
    "wal_bytes":3,"ssts":["1.sst"],"hnsw_files":[]}"#;

fn check(tar: &[u8]) -> (&'static str, String) {
    let dir = tempfile::tempdir().unwrap();
    let to = dir.path().join("b");
    why(unpack(tar, &to).and_then(|()| manifest(&to).map(drop)))
}

#[test]
fn a_backup_must_hold_what_its_manifest_names() {
    let sst = ("sst/1.sst", &b"rows"[..]);
    let (wal, schema) = (("wal.log", &b"log"[..]), ("schema.rhype", &b""[..]));
    let m = ("MANIFEST.json", MANIFEST);
    let whole = tar_of(&[sst, wal, schema, m]);
    assert_eq!(check(&whole).0, "good");
    assert_eq!(check(&whole[..1024 + 300]).0, "bad");
    for (left, said) in [
        (vec![wal, schema, m], "sst/1.sst"),
        (vec![sst, schema, m], "wal.log"),
        (vec![sst, wal, m], "schema.rhype"),
        (vec![sst, wal, schema], "no manifest"),
        (vec![sst, ("wal.log", b"lo"), schema, m], "2 bytes"),
        (
            vec![sst, wal, schema, ("MANIFEST.json", b"{}")],
            "no backup's",
        ),
    ] {
        let (verdict, why) = check(&tar_of(&left));
        assert!(verdict == "bad" && why.contains(said), "{said}: {why}");
    }
    // A restore loads a table whether or not the manifest knows it.
    let (verdict, why) = check(&tar_of(&[sst, ("sst/2.sst", b"more"), wal, schema, m]));
    assert!(
        verdict == "could not tell" && why.contains("doesn't list"),
        "{why}"
    );
    let v2 = String::from_utf8_lossy(MANIFEST).replace("backup-v1", "backup-v2");
    let newer = tar_of(&[sst, wal, schema, ("MANIFEST.json", v2.as_bytes())]);
    assert_eq!(check(&newer).0, "could not tell");
}

#[test]
fn an_archive_reaches_nothing_outside_its_directory() {
    let mut b = tar::Builder::new(Vec::new());
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(tar::EntryType::Symlink);
    h.set_size(0);
    b.append_link(&mut h, "sst", "/etc").unwrap();
    assert_eq!(check(&b.into_inner().unwrap()).0, "bad");

    let mut climbing = tar_of(&[("aaaaaaaaaa", b"x")]);
    climbing[..10].copy_from_slice(b"../../../x");
    let sum: u32 = climbing[..512]
        .iter()
        .enumerate()
        .map(|(i, b)| {
            if (148..156).contains(&i) {
                32
            } else {
                *b as u32
            }
        })
        .sum();
    climbing[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    let (verdict, why) = check(&climbing);
    assert!(verdict == "bad" && why.contains("no backup does"), "{why}");
}
