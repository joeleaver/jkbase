//! App disks in the check VM. What e2fsck finds is tried without one (jkbase-copycheck, `disk`):
//! left for here are the static e2fsck in the image, the drive that may be written, the kernel's mount, and
//! disks as only a kernel leaves them, which tools/keeper-check-onbox.sh makes in `disks/`.
//!
//! **What this could decide:** whether disk copies may be turned on. If a sound disk isn't good
//! here, every app's copies would be told bad or unsure, and the keeper mustn't judge disks yet.

use super::*;

fn tool(name: &str, args: &[&str], image: &Path) {
    let mut c = Command::new(name);
    c.args(args).arg(image).stdout(Stdio::null());
    let status = c.env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin").status();
    assert!(status.unwrap().success(), "{name}");
}

/// A sparse disk with an orphan and a transaction still in its journal, as a running app's is.
fn disk(dir: &Path) -> Sample {
    let main = dir.join("work/disk");
    File::create(&main).unwrap().set_len(1 << 30).unwrap();
    tool("mkfs.ext4", &["-F", "-q"], &main);
    let (data, script) = (dir.join("work/data"), dir.join("work/script"));
    std::fs::write(&data, vec![b'x'; 4096]).unwrap();
    let d = data.display();
    std::fs::write(&script, format!("write {d} f\nwrite {d} g\n")).unwrap();
    let f = script.to_str().unwrap();
    tool("debugfs", &["-w", "-f", f], &main);
    // The first two files of a new file system are inodes 12 and 13, or 13 and 14 with an orphan file.
    let journal = "unlink g\nset_inode_field <14> links_count 0\nset_super_value last_orphan 14\n";
    std::fs::write(&script, format!("{journal}jo -c\njw -b 9000 {d}\njc\n")).unwrap();
    tool("debugfs", &["-w", "-f", f], &main);
    Sample {
        kind: CopyKind::Item(ItemKind::Disk),
        main,
        parts: vec![],
        seq: None,
    }
}

/// One that a kernel had mounted.
fn mounted(dir: &Path, name: &str) -> Sample {
    Sample {
        kind: CopyKind::Item(ItemKind::Disk),
        main: dir.join("disks").join(name),
        parts: vec![],
        seq: None,
    }
}

pub async fn cases(b: &mut Bench) {
    use Want::*;
    let c = disk(&b.dir);
    // Each from a fresh duplicate, as a check changes its copy.
    let h = b.harmed(&c, |_| {});
    b.check("an app's disk", "real", &h, Good, DAY).await;
    for (what, name) in [
        ("  grown while mounted", "grown"),
        ("  its orphan file in use", "orphan"),
    ] {
        let h = b.harmed(&mounted(&b.dir, name), |_| {});
        b.check(what, "real", &h, Good, DAY).await;
    }
    let h = b.harmed(&c, |p| {
        tool("debugfs", &["-w", "-R", "feature ^has_journal"], p)
    });
    b.check("  its journal gone", "real", &h, Bad(""), DAY)
        .await;
    let h = b.harmed(&c, |p| cut(p, 512 << 20));
    b.check("  cut in half", "real", &h, Bad("needs repair"), DAY)
        .await;
    let h = b.harmed(&c, |p| std::fs::write(p, vec![0; 1 << 20]).unwrap());
    b.check("  all zeros", "real", &h, Bad("no ext4"), DAY)
        .await;
    let h = b.harmed(&c, |p| {
        tool("debugfs", &["-w", "-R", "feature FEATURE_I30"], p)
    });
    b.check(
        "  a feature nobody knows",
        "real",
        &h,
        Unsure("e2fsck"),
        DAY,
    )
    .await;
}
