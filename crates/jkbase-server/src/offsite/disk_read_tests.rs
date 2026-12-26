//! The reader alone: every byte of a sparse image, and each way it ends early.

use super::*;
use crate::offsite::disk_limits::FsRoom;
use crate::offsite::disk_stand_in::{MB, Rig, limits, rig};
use std::sync::atomic::AtomicUsize;

/// A reader of `p`'s image, whose frozen device is a file of the same bytes.
fn reader(r: &Rig, limits: &DiskLimits) -> io::Result<(DiskReader, Wanted)> {
    let image = File::open(r.devices.image("p")).unwrap();
    let view = r.devices.dir.join("view");
    std::fs::copy(r.devices.image("p"), &view).unwrap();
    let places = [r.devices.dir.clone(), r.worker.setup.work_dir.clone()];
    let files = (image, File::open(view).unwrap());
    DiskReader::new("p", files, r.devices(), limits, places)
}

fn ended(e: io::Error) -> Option<Ended> {
    Ended::of(&jkbase_backup::Error::Source(e))
}

/// Holes at the start, in the middle and at the end; runs longer than a chunk, and shorter; an end
/// that is no whole block; read in pieces of any size. And only what is data is paid for.
#[tokio::test]
async fn a_sparse_image_is_read_exactly() {
    let r = rig().await;
    let kb = 1024u64;
    let cases: [(u64, &[(u64, u64)]); 7] = [
        (512, &[]),
        (512, &[(0, 512)]),
        (8 * kb + 512, &[(8 * kb, 512)]),
        (5 << 20, &[]),
        (5 << 20, &[(0, 5 << 20)]),
        (
            4 << 20,
            &[(64 * kb, 4 * kb), (kb << 10, (kb << 10) + 8 * kb)],
        ),
        (
            (3 << 20) + 1536,
            &[(0, 4 * kb), ((3 << 20) - 4 * kb, 4 * kb + 1536)],
        ),
    ];
    for (n, (len, runs)) in cases.into_iter().enumerate() {
        let image = File::create(r.devices.image("p")).unwrap();
        image.set_len(len).unwrap();
        for (at, long) in runs {
            let data: Vec<u8> = (0..*long).map(|i| (i % 251) as u8 + 1).collect();
            image.write_all_at(&data, *at).unwrap();
        }
        image.sync_all().unwrap();
        let want = std::fs::read(r.devices.image("p")).unwrap();
        for piece in [1000, 4096, 3 * MB] {
            let limits = DiskLimits {
                pace: ReadLimit::bytes_per_sec(1 << 40),
                ..limits()
            };
            let (mut from, _wanted) = reader(&r, &limits).unwrap();
            assert_eq!(from.len(), len);
            let (mut got, mut buf) = (Vec::new(), vec![7; piece]);
            loop {
                match from.read(&mut buf).unwrap() {
                    0 => break,
                    n => got.extend_from_slice(&buf[..n]),
                }
            }
            assert!(got == want, "case {n}, by {piece}");
            let data: u64 = runs.iter().map(|(_, long)| long).sum();
            let paid = limits.pace.taken();
            assert!((data..=data + 8 * kb).contains(&paid), "case {n}: {paid}");
        }
    }
}

/// What the app writes meanwhile is in the image, not in the frozen device, holes included.
#[tokio::test]
async fn what_is_written_meanwhile_is_not_read() {
    let r = rig().await;
    r.project("p", "t");
    let want = std::fs::read(r.devices.image("p")).unwrap();
    let (mut from, _wanted) = reader(&r, &limits()).unwrap();
    let mut got = vec![0; 10];
    from.read_exact(&mut got).unwrap();
    let image = File::options().write(true).open(r.devices.image("p"));
    image.unwrap().write_all_at(&vec![9; 3 * MB], 0).unwrap();
    from.read_to_end(&mut got).unwrap();
    assert!(got == want);
}

#[tokio::test]
async fn a_length_no_disk_has_is_refused() {
    let r = rig().await;
    for len in [0, 511, 4097] {
        let image = File::create(r.devices.image("p")).unwrap();
        image.set_len(len).unwrap();
        assert!(reader(&r, &limits()).is_err(), "{len}");
    }
    // Nor one its frozen device doesn't have.
    r.project("p", "t");
    let files = (
        File::open(r.devices.image("p")).unwrap(),
        File::create(r.devices.dir.join("empty")).unwrap(),
    );
    let places = [r.devices.dir.clone(), r.devices.dir.clone()];
    assert!(DiskReader::new("p", files, r.devices(), &limits(), places).is_err());
}

#[tokio::test]
async fn it_ends_once_unwanted_or_too_long() {
    let r = rig().await;
    r.project("p", "t");
    let mut out = Vec::new();
    let (mut from, wanted) = reader(&r, &limits()).unwrap();
    drop(wanted);
    assert_eq!(
        ended(from.read_to_end(&mut out).unwrap_err()),
        Some(Ended::Unwanted)
    );
    let limits = DiskLimits {
        reading: Duration::ZERO,
        ..limits()
    };
    let (mut from, _wanted) = reader(&r, &limits).unwrap();
    assert_eq!(
        ended(from.read_to_end(&mut out).unwrap_err()),
        Some(Ended::TooLong)
    );
    assert!(out.is_empty());
}

/// Nor does it go on through a hole, of which there may be hundreds of GB.
#[tokio::test]
async fn a_hole_is_read_no_longer_than_data() {
    let r = rig().await;
    let image = File::create(r.devices.image("p")).unwrap();
    image.set_len(64 * MB as u64).unwrap();
    let mut out = vec![0; MB];
    for why in [Ended::Unwanted, Ended::TooLong] {
        let limits = DiskLimits {
            reading: Duration::from_millis(300),
            ..limits()
        };
        let (mut from, wanted) = reader(&r, &limits).unwrap();
        from.read_exact(&mut out).unwrap();
        match why {
            Ended::Unwanted => wanted.no_more(),
            _ => std::thread::sleep(limits.reading),
        }
        assert_eq!(ended(from.read_exact(&mut out).unwrap_err()), Some(why));
    }
}

/// A device that hands out at most `most` bytes at a time, and takes only what `O_DIRECT` does.
struct Short {
    file: File,
    most: usize,
}

impl FileExt for Short {
    fn read_at(&self, buf: &mut [u8], at: u64) -> io::Result<usize> {
        assert!(at.is_multiple_of(4096) && buf.len().is_multiple_of(4096));
        assert!(buf.as_ptr().addr().is_multiple_of(4096));
        let most = buf.len().min(self.most);
        self.file.read_at(&mut buf[..most], at)
    }

    fn write_at(&self, _: &[u8], _: u64) -> io::Result<usize> {
        unreachable!()
    }
}

/// Reads cut short go on from a whole block; one that brings none is an error, never the end.
#[tokio::test]
async fn short_reads_lose_nothing() {
    let r = rig().await;
    let data: Vec<u8> = (0..MB + 512).map(|i| (i % 251) as u8 + 1).collect();
    std::fs::write(r.devices.image("p"), &data).unwrap();
    for (most, whole) in [
        (4096, true),
        (5000, true),
        (MB, true),
        (4095, false),
        (0, false),
    ] {
        let open = || File::open(r.devices.image("p")).unwrap();
        let view = Short { file: open(), most };
        let places = [r.devices.dir.clone(), r.devices.dir.clone()];
        let files = (open(), view, data.len() as u64);
        let (mut from, _wanted) =
            DiskReader::over("p", files, r.devices(), &limits(), places).unwrap();
        let mut got = Vec::new();
        let read = from.read_to_end(&mut got);
        match whole {
            true => assert!(read.is_ok() && got == data, "{most}"),
            false => assert_eq!(read.unwrap_err().kind(), io::ErrorKind::UnexpectedEof),
        }
    }
}

/// It looks at both places every so many bytes, and gives up at a tenth left.
#[tokio::test]
async fn it_gives_up_before_the_disk_is_full() {
    let r = rig().await;
    r.project("p", "t");
    for (tight, free, fits) in [("disks", 9, false), ("work", 9, false), ("work", 10, true)] {
        let looks = Arc::new(AtomicUsize::new(0));
        let counted = looks.clone();
        let limits = DiskLimits {
            look_every: 2 * MB as u64,
            room: Arc::new(move |p| {
                counted.fetch_add(1, Relaxed);
                let free = if p.ends_with(tight) { free } else { 90 };
                Ok(FsRoom {
                    dev: 1,
                    total: 100,
                    free,
                })
            }),
            ..limits()
        };
        let (mut from, _wanted) = reader(&r, &limits).unwrap();
        let read = from.read_to_end(&mut Vec::new());
        assert_eq!(read.is_ok(), fits, "{tight} at {free}");
        if let Err(e) = read {
            assert_eq!(ended(e), Some(Ended::NoRoom));
        } else {
            assert_eq!(looks.load(Relaxed), 2, "once in the 2 MB of data");
        }
    }
}

/// Not being able to tell how full a place is ends the copy too, and isn't taken for the disk's error.
#[tokio::test]
async fn it_gives_up_if_the_room_cant_be_told() {
    let r = rig().await;
    r.project("p", "t");
    let limits = DiskLimits {
        look_every: 1,
        room: Arc::new(|_| Err(io::ErrorKind::PermissionDenied.into())),
        ..limits()
    };
    let (mut from, _wanted) = reader(&r, &limits).unwrap();
    let e = from.read_to_end(&mut Vec::new()).unwrap_err();
    assert_eq!(ended(e), Some(Ended::Unsure));
}

/// For its own app's memory snapshot it waits as long as that takes, for others' only so long.
#[tokio::test]
async fn it_makes_way_for_memory_snapshots() {
    let r = rig().await;
    r.project("p", "t");
    let limits = DiskLimits {
        others: Duration::from_millis(100),
        ..limits()
    };
    r.devices.said().memory = Some(Whose::Others);
    let (mut from, _wanted) = reader(&r, &limits).unwrap();
    let start = std::time::Instant::now();
    from.read_to_end(&mut Vec::new()).unwrap();
    assert!(start.elapsed() >= limits.others);

    r.devices.said().memory = Some(Whose::Own);
    let (mut from, _wanted) = reader(&r, &limits).unwrap();
    let reading = std::thread::spawn(move || from.read_to_end(&mut Vec::new()));
    std::thread::sleep(Duration::from_millis(300));
    assert!(!reading.is_finished(), "it waits for its own");
    r.devices.said().memory = None;
    assert_eq!(reading.join().unwrap().unwrap(), 3 * MB);

    // Even so it ends in time.
    r.devices.said().memory = Some(Whose::Own);
    let limits = DiskLimits {
        reading: Duration::from_millis(100),
        ..limits
    };
    let (mut from, _wanted) = reader(&r, &limits).unwrap();
    let e = from.read_to_end(&mut Vec::new()).unwrap_err();
    assert_eq!(ended(e), Some(Ended::TooLong));
}
