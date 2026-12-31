//! The survey against the unpack it sizes: equal charges, a bounded link pass, the manifest,
//! and the header types refused or skipped.

use super::super::{JobDisk, TargetWrites, ops};
use super::*;

fn root(name: &str) -> PathBuf {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("jkb-survey-{name}-{n}"))
}

/// One entry of a test archive.
enum E<'a> {
    File(&'a str, usize),
    Dir(&'a str),
    Symlink(&'a str, &'a str),
    HardLink(&'a str, &'a str),
}

fn gnu(ty: EntryType, size: u64) -> tar::Header {
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(ty);
    h.set_size(size);
    h.set_mode(0o755);
    h
}

fn tar_gz(entries: &[E<'_>]) -> Vec<u8> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(gz);
    for e in entries {
        match *e {
            E::File(p, n) => {
                let mut h = gnu(EntryType::Regular, n as u64);
                tar.append_data(&mut h, p, std::io::repeat(1).take(n as u64))
                    .unwrap();
            }
            E::Dir(p) => {
                let mut h = gnu(EntryType::Directory, 0);
                tar.append_data(&mut h, p, std::io::empty()).unwrap();
            }
            E::Symlink(p, to) => {
                let mut h = gnu(EntryType::Symlink, 0);
                tar.append_link(&mut h, p, to).unwrap();
            }
            E::HardLink(p, to) => {
                let mut h = gnu(EntryType::Link, 0);
                tar.append_link(&mut h, p, to).unwrap();
            }
        }
    }
    tar.into_inner().unwrap().finish().unwrap()
}

/// The survey charges exactly what the unpack does — for an archive out of tree order too,
/// whose revisited parents are charged again by both — and a link pass over the tree stays
/// within its link bound plus the destination and one ancestor.
#[test]
fn the_survey_is_exactly_what_the_unpack_charges() {
    let tgz = tar_gz(&[
        E::Dir("a"),
        E::File("a/one.txt", 5000),
        E::File("b/c/two.bin", 1 << 20),
        E::File("a/d/three", 0),
        E::Symlink("a/up", "../b"),
        E::File("b/c/four", 1),
        E::HardLink("a/d/again", "b/c/four"),
        E::Dir("b/c/e"),
        E::File("jkbase.toml", 7),
    ]);
    let survey = survey(&tgz[..], u64::MAX, "t").unwrap();
    assert_eq!(survey.manifest.as_deref(), Some(&[1u8; 7][..]));

    let dir = root("equal");
    let job = JobDisk::for_test(&dir);
    let dest = job.workspace().join("src");
    std::fs::create_dir(&dest).unwrap();
    let mut w = TargetWrites::new(job.clone(), u64::MAX);
    unpack_tar_gz(&mut w, &tgz[..], &dest, "t").unwrap();
    assert_eq!(w.charged(), survey.unpack);

    let mut l = TargetWrites::new(job.clone(), u64::MAX);
    ops::link_tree(&mut l, &dest, &job.workspace().join("x/input"), Default::default()).unwrap();
    assert!(
        l.charged() <= survey.link + 2 * BLOCK,
        "{} > {}",
        l.charged(),
        survey.link
    );
    drop((w, l, job));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_manifest_must_be_a_small_regular_file() {
    let err = survey(
        &tar_gz(&[E::Symlink("jkbase.toml", "/etc/passwd")])[..],
        u64::MAX,
        "t",
    );
    assert!(format!("{:#}", err.unwrap_err()).contains("regular file"));
    let big = (MAX_MANIFEST_BYTES + 1) as usize;
    let err = survey(&tar_gz(&[E::File("jkbase.toml", big)])[..], u64::MAX, "t");
    assert!(format!("{:#}", err.unwrap_err()).contains("larger"));
    let none = survey(&tar_gz(&[E::File("sub/jkbase.toml", 3)])[..], u64::MAX, "t").unwrap();
    assert_eq!(none.manifest, None, "only the root one");
}

/// A raw `.tar.gz` of `(header, data)` pairs, with checksums set.
fn raw(entries: Vec<(tar::Header, Vec<u8>)>) -> Vec<u8> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(gz);
    for (mut h, data) in entries {
        h.set_size(data.len() as u64);
        h.set_cksum();
        tar.append(&h, &data[..]).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

fn named(mut h: tar::Header, name: &str, ty: EntryType) -> tar::Header {
    h.set_path(name).unwrap();
    h.set_entry_type(ty);
    h.set_mode(0o644);
    h
}

/// A pax global header (`git archive` writes one) is skipped. A GNU long-name record on an
/// old v7 header, which tar-rs passes through unapplied, refuses the archive: the entry after
/// it would not be named what its archiver meant.
#[test]
fn a_global_header_is_skipped_and_an_unapplied_long_name_refused() {
    let global = raw(vec![
        (
            named(
                tar::Header::new_ustar(),
                "pax_global_header",
                EntryType::XGlobalHeader,
            ),
            b"9 a=b\n".to_vec(),
        ),
        (
            named(tar::Header::new_gnu(), "f", EntryType::Regular),
            b"x".to_vec(),
        ),
    ]);
    assert_eq!(survey(&global[..], u64::MAX, "t").unwrap().unpack, BLOCK);

    let long = raw(vec![
        (
            named(
                tar::Header::new_old(),
                "././@LongLink",
                EntryType::GNULongName,
            ),
            b"a/b/c\0".to_vec(),
        ),
        (
            named(tar::Header::new_old(), "f", EntryType::Regular),
            b"x".to_vec(),
        ),
    ]);
    let err = survey(&long[..], u64::MAX, "t").unwrap_err();
    assert!(format!("{err:#}").contains("old-style header"), "{err:#}");
}
