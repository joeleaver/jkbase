//! A new disk image has its name only once it is whole: a file by that name is taken for a disk with
//! somebody's data, never to be formatted again.

use crate::Result;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use tokio::fs;

/// What an image is called until then. No disk ends like this, whatever its id.
fn unfinished(img: &Path) -> PathBuf {
    let mut name = img.as_os_str().to_owned();
    name.push(".new");
    name.into()
}

/// Remove what a crash left of a [`create`]. Only for who has the disk's lease, as `create` is.
pub(crate) fn clear(img: &Path) -> Result<()> {
    match std::fs::remove_file(unfinished(img)) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// Make `img`, sparse and with an empty ext4. mkfs.ext4 on a regular file needs no loop device and
/// no root.
pub(crate) async fn create(img: &Path, size_bytes: u64) -> Result<()> {
    clear(img)?;
    let new = unfinished(img);
    let made = async {
        let f = fs::File::create_new(&new).await?;
        f.set_len(size_bytes).await?;
        crate::localloop_disk::run("mkfs.ext4", &["-F", "-q", new.to_str().unwrap()]).await?;
        f.sync_all().await?;
        fs::rename(&new, img).await?;
        Ok(())
    }
    .await;
    if made.is_err() {
        let _ = clear(img);
        return made;
    }
    if let Some(dir) = img.parent() {
        fs::File::open(dir).await?.sync_all().await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::localloop_disk::LocalLoop;
    use crate::{DataDiskProvider, Ensured};
    use std::os::unix::fs::FileExt;

    const MIB: u64 = 1 << 20;

    fn is_ext4(img: &std::path::Path) -> bool {
        let mut magic = [0; 2];
        let f = std::fs::File::open(img).unwrap();
        f.read_exact_at(&mut magic, 1024 + 56).unwrap();
        magic == [0x53, 0xef]
    }

    /// Needs mkfs.ext4 only.
    #[tokio::test]
    async fn an_image_that_could_not_be_formatted_is_no_disk() {
        let dir = tempfile::tempdir().unwrap();
        let p = LocalLoop::open(dir.path()).unwrap();
        let files = || std::fs::read_dir(dir.path()).unwrap().count();
        // Too small for any filesystem, so mkfs refuses.
        p.ensure("d", 1024).await.unwrap_err();
        assert!(!p.exists("d").await.unwrap());
        assert_eq!(files(), 0);
        assert_eq!(p.ensure("d", 8 * MIB).await.unwrap(), Ensured::Created);
        assert!(is_ext4(&dir.path().join("d.img")));
        assert_eq!(files(), 1);
    }

    #[tokio::test]
    async fn what_a_crash_left_is_no_disk_and_goes() {
        let dir = tempfile::tempdir().unwrap();
        let p = LocalLoop::open(dir.path()).unwrap();
        let (left, img) = (dir.path().join("d.img.new"), dir.path().join("d.img"));
        std::fs::write(&left, vec![7; 9 * MIB as usize]).unwrap();
        assert!(!p.exists("d").await.unwrap());
        assert_eq!(p.ensure("d", 8 * MIB).await.unwrap(), Ensured::Created);
        assert!(is_ext4(&img) && !left.exists());
        assert_eq!(img.metadata().unwrap().len(), 8 * MIB);
        // With the disk goes all of it.
        std::fs::write(&left, "").unwrap();
        p.destroy("d").await.unwrap();
        assert!(!left.exists() && !img.exists());
    }

    /// Not being able to look is no reason to put an empty disk there.
    #[tokio::test]
    async fn a_disk_that_cannot_be_looked_up_is_not_made_anew() {
        let dir = tempfile::tempdir().unwrap();
        let p = LocalLoop::open(dir.path()).unwrap();
        let img = dir.path().join("d.img");
        std::os::unix::fs::symlink(&img, &img).unwrap();
        p.ensure("d", 8 * MIB).await.unwrap_err();
        assert!(img.is_symlink());
    }
}
