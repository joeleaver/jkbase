use crate::pace::{Host, Timing};
use jkbase_objectstore::ObjectStore;
use std::cell::Cell;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::Duration;

const SIGNATURE: &str = "af0b18855948e00f8d29ee0fe16ea1feacc0748e40fd7d112237f237c26097b8";

/// In every content here, never in an answer.
const CONTENT: &str = "tenant-content";

fn unsigned(chunks: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for c in chunks {
        out.extend(format!("{:x}\r\n", c.len()).bytes());
        out.extend(*c);
        out.extend(b"\r\n");
    }
    out.extend(b"0\r\nx-amz-checksum-crc32:y/Q5Jg==\r\n\r\n");
    out
}

fn signed(data: &[u8], trailer: &str) -> Vec<u8> {
    let mut out = format!("{:x};chunk-signature={SIGNATURE}\r\n", data.len()).into_bytes();
    out.extend(data);
    out.extend(format!("\r\n0;chunk-signature={SIGNATURE}\r\n{trailer}\r\n").bytes());
    out
}

fn quiet() -> Host {
    let short = Duration::from_millis(2);
    Host {
        busy_ms: Box::new(|_| Some([("sda".to_string(), 0)].into())),
        now: Box::new(|| 12 * 3600),
        stop: Box::new(|| false),
        timing: Timing {
            work: Duration::from_secs(3600),
            settle: short,
            look: short,
            patience: Duration::from_millis(20),
        },
    }
}

fn run(host: &Host, args: &[&Path]) -> (u8, String) {
    let mut out = Vec::new();
    let fixed = ["find-framed-pieces", "--rate", "200"].map(Path::new);
    let code = crate::run(
        fixed.iter().chain(args).map(|a| a.as_os_str()),
        host,
        &mut out,
    );
    (code, String::from_utf8(out).unwrap())
}

/// The numbers of `project`, after its name.
fn row(out: &str, project: &str) -> Option<Vec<u64>> {
    let line = out
        .lines()
        .find_map(|l| l.strip_prefix(&format!("{project}\t")))?;
    Some(line.split('\t').map(|n| n.parse().unwrap()).collect())
}

fn files(dir: &Path, found: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let e = e.unwrap();
        if e.file_type().unwrap().is_dir() {
            files(&e.path(), found);
        } else {
            found.push(e.path());
        }
    }
}

#[tokio::test]
async fn framed_pieces_are_counted_and_nothing_else_is_told() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::set_permissions(&root, PermissionsExt::from_mode(0o700)).unwrap();
    let stores = root.join("objectstore");

    let part = CONTENT.repeat((5 << 20) / CONTENT.len() + 1).into_bytes();
    let data = CONTENT.as_bytes();
    let trailer =
        format!("x-amz-checksum-crc32:y/Q5Jg==\r\nx-amz-trailer-signature:{SIGNATURE}\r\n");
    let with_trailer = [
        unsigned(&[]),
        unsigned(&[data]),
        unsigned(&[&part]),
        unsigned(&[&part, data]),
    ];
    let one_signed = signed(data, "");
    let signed_trailer = signed(data, &trailer);
    let mut cut_short = unsigned(&[data]);
    cut_short.remove(5);
    let healthy = [
        Vec::new(),
        b"0".to_vec(),
        data.to_vec(),
        part.clone(),
        [b"64\r\n", data].concat(),
        [data, b"\r\n0\r\nx-amz-checksum-crc32:y/Q5Jg==\r\n\r\n"].concat(),
        // Both ends, but no chunk of that size fits; and ends of two kinds.
        cut_short,
        [b"4\r\n", data, b"\r\n", &one_signed[..]].concat(),
    ];

    let shop = ObjectStore::open(stores.join("shop")).unwrap();
    shop.create_bucket("secret-bucket").await.unwrap();
    let framed = with_trailer.iter().chain([&one_signed, &signed_trailer]);
    for (n, bytes) in framed.chain(&healthy).enumerate() {
        let key = format!("secret-key-{n}");
        let put = shop.put_object("secret-bucket", &key, &bytes[..], "text/plain", None);
        put.await.unwrap();
    }
    drop(shop);

    // What must not be read: a link out of the store, one to a project, an unfinished write.
    let outside = root.join("outside");
    std::fs::write(&outside, &one_signed).unwrap();
    let segments = stores.join("shop/.segments");
    std::fs::create_dir_all(segments.join("ab")).unwrap();
    symlink(&outside, segments.join("ab/abab")).unwrap();
    symlink(stores.join("shop"), stores.join("linked")).unwrap();
    std::fs::write(segments.join(".tmp/cdcd"), &one_signed).unwrap();

    // Layout 1: an object, a part, and bytes that were never committed.
    let old = stores.join("old/secret-bucket");
    std::fs::create_dir_all(old.join(".uploads/12ab")).unwrap();
    for (piece, beside) in [
        ("6b6579", "6b6579.meta"),
        (".uploads/12ab/part-1", ".uploads/12ab/part-1.md5"),
    ] {
        std::fs::write(old.join(piece), &with_trailer[1]).unwrap();
        std::fs::write(old.join(beside), "{}").unwrap();
    }
    std::fs::write(old.join("6b657a"), &with_trailer[1]).unwrap();

    // Without --read it stops at the number of names: 14 and the link, and 2.
    let (code, out) = run(&quiet(), &[&stores]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("\n17 pieces, "), "{out}");
    assert!(out.starts_with("Others keep the stores' disks (sda) busy 0% "));
    assert!(row(&out, "shop").is_none());

    let (read, position) = (Path::new("--read"), Path::new("--position"));
    let file = root.join("whole.json");
    let (code, whole) = run(&quiet(), &[read, position, &file, &stores]);
    assert_eq!(code, 0, "{whole}");
    let size = |of: &[Vec<u8>]| of.iter().map(|b| b.len() as u64).sum::<u64>();
    let (a, b, c) = (
        size(&with_trailer),
        one_signed.len() as u64,
        signed_trailer.len() as u64,
    );
    let shop = vec![14, 6, a + b + c, 4, a, 1, b, 1, c, 0, 0, 1];
    assert_eq!(row(&whole, "shop").unwrap(), shop);
    let one = with_trailer[1].len() as u64;
    let old = vec![2, 2, 2 * one, 2, 2 * one, 0, 0, 0, 0, 0, 0, 0];
    assert_eq!(row(&whole, "old").unwrap(), old);
    assert_eq!(row(&whole, "linked").unwrap()[0], 0);

    // Stopped again and again, while counting and while reading, it comes to the same.
    let file = root.join("parts.json");
    let (mut stops, mut counting) = (0, 0);
    let last = loop {
        let asked = Cell::new(0);
        let mut host = quiet();
        host.stop = Box::new(move || {
            asked.set(asked.get() + 1);
            asked.get() > 36
        });
        match run(&host, &[read, position, &file, &stores]) {
            (0, out) => break out,
            (code, out) => {
                assert_eq!(code, 5, "{out}");
                counting += u32::from(out.contains("Still counting"));
            }
        }
        stops += 1;
        assert!(stops < 100, "it gets nowhere");
    };
    assert!(counting > 0 && stops > counting, "{counting} of {stops}");
    let kept = |file: &Path| -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap()
    };
    let (parts, once) = (kept(&file), kept(&root.join("whole.json")));
    for number in ["pieces", "listings"] {
        assert_eq!(parts[number], once[number]);
    }
    for project in ["shop", "old", "linked"] {
        assert_eq!(row(&last, project), row(&whole, project));
    }

    // A finished pass is told again, not begun again.
    assert!(
        run(&quiet(), &[read, position, &file, &stores])
            .1
            .contains("was finished")
    );

    let mode = std::fs::metadata(&file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let told = [out, whole, last, std::fs::read_to_string(&file).unwrap()].concat();
    let mut names = Vec::new();
    files(&stores.join("shop"), &mut names);
    files(&stores.join("old"), &mut names);
    for path in names {
        assert!(!told.contains(path.file_name().unwrap().to_str().unwrap()));
    }
    for secret in ["secret", CONTENT, SIGNATURE] {
        assert!(!told.contains(secret));
    }
}

#[test]
fn it_stands_back_and_never_writes_in_the_stores() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let stores = root.join("objectstore");
    std::fs::create_dir_all(stores.join("shop/.segments/ab")).unwrap();
    std::fs::write(stores.join("shop/.segments/ab/ab"), "x").unwrap();

    let mut busy = quiet();
    let waited = Cell::new(0);
    busy.busy_ms = Box::new(move |_| {
        waited.set(waited.get() + 1_000_000_000);
        Some([("sda".to_string(), waited.get())].into())
    });
    assert_eq!(run(&busy, &[&stores]).0, 3);

    let mut window = quiet();
    window.now = Box::new(|| 6 * 3600);
    assert_eq!(run(&window, &[&stores]).0, 4);

    let inside = stores.join("shop/position");
    let args = [
        Path::new("--read"),
        Path::new("--position"),
        &inside,
        &stores,
    ];
    let (code, out) = run(&quiet(), &args);
    assert_eq!(code, 1);
    assert!(out.contains("lies in the stores"), "{out}");
    assert!(!inside.exists());
}
