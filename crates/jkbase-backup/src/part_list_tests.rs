use super::*;
use crate::testutil::{entry, file_ref};
use jkbase_seal::DataKey;

fn parts(dir: &Path, n: usize) -> Vec<FileRef> {
    let one = entry(dir, b"segment", FileRole::Part);
    (0..n)
        .map(|_| {
            let mut f = one.clone();
            f.id = ObjectId::random();
            f
        })
        .collect()
}

fn bytes_of(entries: Vec<FileRef>) -> Vec<u8> {
    let mut out = Vec::new();
    write(entries, &mut out).unwrap();
    out
}

fn line_of(f: &FileRef) -> Vec<u8> {
    let mut l = serde_json::to_vec(f).unwrap();
    l.push(b'\n');
    l
}

fn refused(bytes: &[u8], why: &str) {
    match read(bytes) {
        Err(Error::BadRecord(m)) => assert!(m.contains(why), "{m:?} isn't {why:?}"),
        other => panic!("expected a refusal for {why:?}, got {other:?}"),
    }
}

#[test]
fn a_list_round_trips_in_plaintext() {
    let dir = tempfile::tempdir().unwrap();
    let list = parts(dir.path(), 3);
    let bytes = bytes_of(list.clone());
    assert_eq!(bytes.iter().filter(|&&b| b == b'\n').count(), 3);
    let back = read(&bytes[..]).unwrap();
    assert_eq!(back.len(), 3);
    for (a, b) in list.iter().zip(&back) {
        assert_eq!(
            (a.id, &a.version_id, a.data_size),
            (b.id, &b.version_id, b.data_size)
        );
        assert!(a.key == b.key);
    }
    // Written one byte at a time, it parses the same.
    let mut p = Parser::new();
    for b in &bytes {
        p.write_all(std::slice::from_ref(b)).unwrap();
    }
    assert_eq!(p.finish().unwrap().len(), 3);
}

#[test]
fn a_list_round_trips_through_seal_and_open() {
    let dir = tempfile::tempdir().unwrap();
    let list = parts(dir.path(), 1000);
    let id = ObjectId::random();
    let key = DataKey::generate().object_key(&id);
    let (tmp, sealed) = seal_local(&key, &id, list.clone(), dir.path()).unwrap();
    let f = file_ref(id, key, Encoding::Zstd, &sealed, FileRole::PartList);
    f.validate().unwrap();
    let back = open(&f, tmp.path()).unwrap();
    assert_eq!(back.len(), 1000);
    assert!(back.iter().zip(&list).all(|(a, b)| a.id == b.id));

    // Named as anything but a part list, or with another key, it doesn't open.
    let mut as_main = f.clone();
    as_main.role = FileRole::Main;
    assert!(open(&as_main, tmp.path()).is_err());
    let mut wrong_key = f.clone();
    wrong_key.key = DataKey::generate().object_key(&f.id);
    assert!(open(&wrong_key, tmp.path()).is_err());
    // A record claiming less data than the list holds stops at its claim.
    let mut short = f.clone();
    short.data_size -= 1;
    assert!(open(&short, tmp.path()).is_err());
}

/// A sealed list whose plaintext is hostile is refused as a bad list, not merely as an I/O
/// failure, even though the refusal happens mid-open.
#[test]
fn a_sealed_hostile_list_is_refused_as_such() {
    let dir = tempfile::tempdir().unwrap();
    let one = parts(dir.path(), 1).remove(0);
    let mut raw = line_of(&one);
    raw.extend(line_of(&one));
    let id = ObjectId::random();
    let key = DataKey::generate().object_key(&id);
    let (tmp, sealed) = seal_reader(&key, &id, Encoding::Zstd, &raw[..], dir.path()).unwrap();
    let f = file_ref(id, key, Encoding::Zstd, &sealed, FileRole::PartList);
    match open(&f, tmp.path()) {
        Err(Error::BadRecord(m)) => assert!(m.contains("named twice"), "{m}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn hostile_lists_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let one = parts(dir.path(), 1).remove(0);
    let good = line_of(&one);

    // A line past the cap fails as soon as it grows past it, newline or not.
    let mut long = vec![b' '; MAX_LINE + 1];
    refused(&long, "too long");
    long.push(b'\n');
    refused(&long, "too long");
    // Whitespace padding up to the cap is still just JSON, though: the cap is on bytes.
    let mut padded = vec![b' '; MAX_LINE - good.len() + 1];
    padded.extend(&good);
    assert_eq!(read(&padded[..]).unwrap().len(), 1);

    // One entry over the count.
    let mut many = bytes_of(parts(dir.path(), MAX_ENTRIES));
    assert_eq!(read(&many[..]).unwrap().len(), MAX_ENTRIES);
    many.extend(line_of(&parts(dir.path(), 1)[0]));
    refused(&many, "too many");

    let mut dup = good.clone();
    dup.extend(&good);
    refused(&dup, "named twice");

    let mut v = serde_json::to_value(&one).unwrap();
    v["comment"] = "hi".into();
    let mut extra = serde_json::to_vec(&v).unwrap();
    extra.push(b'\n');
    refused(&extra, "unknown field");

    let mut main = one.clone();
    main.role = FileRole::Main;
    refused(&line_of(&main), "isn't a part");
    let mut nested = one.clone();
    nested.role = FileRole::PartList;
    refused(&line_of(&nested), "isn't a part");
    let mut bad_sha = one.clone();
    bad_sha.sealed_sha256.truncate(10);
    refused(&line_of(&bad_sha), "sha256");
    let mut null_version = one.clone();
    null_version.version_id = "null".into();
    refused(&line_of(&null_version), "version id");

    refused(b"", "no parts");
    refused(&good[..good.len() - 1], "inside a line");
    let mut blank = good.clone();
    blank.push(b'\n');
    refused(&blank, "EOF");
}

#[test]
fn the_writer_refuses_what_the_reader_would() {
    let dir = tempfile::tempdir().unwrap();
    let w = |l: Vec<FileRef>| write(l, std::io::sink());
    assert!(w(Vec::new()).is_err());
    assert!(w(parts(dir.path(), MAX_ENTRIES + 1)).is_err());
    let one = parts(dir.path(), 1).remove(0);
    assert!(w(vec![one.clone(), one.clone()]).is_err());
    let mut main = one.clone();
    main.role = FileRole::Main;
    assert!(w(vec![main]).is_err());
    assert!(w(vec![one]).is_ok());
}
