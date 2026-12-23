use super::*;

fn why(r: Result<(), Stop>) -> (&'static str, String) {
    match r {
        Ok(()) => ("good", String::new()),
        Err(Stop::Bad(w)) => ("bad", w),
        Err(Stop::CouldNotTell(w)) => ("could not tell", w),
    }
}

fn export(lines: &[&str]) -> &'static str {
    why(whole_export(lines.join("\n").as_bytes())).0
}

#[test]
fn an_export_counts_only_whole() {
    let head = r#"{"kind":"header"}"#;
    let row = r#"{"kind":"object","type":"T","id":1}"#;
    let end = |n: u64| {
        format!(
            r#"{{"kind":"trailer","complete":true,"counts":{{"T":{{"objects":{n}}},"U":{{}}}}}}"#
        )
    };
    assert_eq!(export(&[head, row, row, &end(2)]), "good");
    assert_eq!(export(&[head, &end(0)]), "good");
    assert_eq!(export(&[head, row, &end(2)]), "bad");
    assert_eq!(export(&[head, row, row, &end(1)]), "bad");
    assert_eq!(export(&[head, row]), "bad");
    assert_eq!(export(&[head, &row[..9]]), "bad");
    assert_eq!(export(&[]), "bad");
    let halted = end(1).replace("true", "false");
    assert_eq!(export(&[head, row, &halted]), "bad");
    assert_eq!(export(&[row, &end(1)]), "could not tell");
    let newer = r#"{"kind":"blob"}"#;
    assert_eq!(export(&[head, newer, &end(0)]), "could not tell");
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
