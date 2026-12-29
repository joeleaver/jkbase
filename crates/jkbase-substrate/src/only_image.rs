//! Taking the loops off one image, for a command run by hand while no server is there to know of any:
//! the VM that had them is dead, and another image is to get the name.
//!
//! Stricter than a server's own release ([`crate::loops`]): that one also unbinds a loop whose image was
//! deleted or replaced. Here such a loop is a refusal, as it may be the last way to somebody's data.

use crate::loops::{Loops, blocking, identity};
use crate::{Result, SubstrateError};
use std::path::{Path, PathBuf};
use std::time::Duration;

const POLL: Duration = Duration::from_millis(10);

/// An image by its name and by the file that has it.
struct OnlyImage {
    loops: Loops,
    img: PathBuf,
    /// Device and inode number.
    is: (u64, u64),
}

/// The loops on `img`, as `/dev/loopN`. An error if there is no such file, or if one is on another file
/// that has or had its name. Changes nothing.
pub fn loops_on_only(img: &Path) -> Result<Vec<String>> {
    OnlyImage::new(Loops::new(), img)?.look()
}

/// Unbind every loop that is on `img`, and wait at most `wait` until there is none. An error, and that
/// loop left as it is, if one is on any other file, whatever number or name it has. No look comes first:
/// a loop that goes with its last user may be going just then, which would fail that.
pub async fn release_only(img: &Path, wait: Duration) -> Result<()> {
    let mut loops = Loops::new();
    loops.wait = wait;
    OnlyImage::new(loops, img)?.release().await
}

/// What became of a loop that was to be unbound.
enum Asked {
    Yes,
    /// It can't be opened, or is bound to nothing: it may be going already.
    LookAgain,
}

impl OnlyImage {
    fn new(loops: Loops, img: &Path) -> Result<Self> {
        let (is, img) = (identity(img)?, img.to_path_buf());
        Ok(Self { loops, img, is })
    }

    fn look(&self) -> Result<Vec<String>> {
        let on = self.loops.using(&self.img)?;
        for dev in &on {
            if self.loops.open(dev)?.backing()? != self.is {
                return Err(another(dev, &self.img));
            }
        }
        Ok(on)
    }

    async fn release(&self) -> Result<()> {
        let mut on = Vec::new();
        let gone = async {
            let mut asked: Vec<String> = Vec::new();
            loop {
                on = self.loops.using(&self.img)?;
                if on.is_empty() {
                    return Ok(());
                }
                for dev in on
                    .iter()
                    .filter(|d| !asked.contains(d))
                    .cloned()
                    .collect::<Vec<_>>()
                {
                    let (l, d, img, is) =
                        (self.loops.clone(), dev.clone(), self.img.clone(), self.is);
                    if let Asked::Yes = blocking(move || unbind(&l, &d, &img, is)).await? {
                        asked.push(dev);
                    }
                }
                tokio::time::sleep(POLL).await;
            }
        };
        // Bounds the unbinding too: whoever closes a loop last waits for its pages.
        match tokio::time::timeout(self.loops.wait, gone).await {
            Ok(done) => done,
            Err(_) => Err(SubstrateError::DiskInUse {
                scope: self.img.display().to_string(),
                by: on.join(", "),
                waited: self.loops.wait,
            }),
        }
    }
}

/// Whose `dev` is, is read and acted on through one open descriptor: its number can't change hands
/// in between.
fn unbind(loops: &Loops, dev: &str, img: &Path, is: (u64, u64)) -> Result<Asked> {
    let Ok(held) = loops.open(dev) else {
        return Ok(Asked::LookAgain);
    };
    let Ok(on) = held.backing() else {
        return Ok(Asked::LookAgain);
    };
    if on != is || identity(img)? != is {
        return Err(another(dev, img));
    }
    held.clear()?;
    Ok(Asked::Yes)
}

fn another(dev: &str, img: &Path) -> SubstrateError {
    SubstrateError::Backend(format!(
        "{dev} is on another file than the one that is {} now: on one that was deleted or replaced, and what \
         is on that goes with the device",
        img.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loops::tests::moving;
    use std::sync::atomic::Ordering::SeqCst;

    /// For what never goes, and for what does.
    const SHORT: Duration = Duration::from_millis(50);
    const LONG: Duration = Duration::from_secs(30);

    #[tokio::test]
    async fn a_loop_on_the_very_image_goes_and_no_other() {
        let d = tempfile::tempdir().unwrap();
        let (l, fake, img) = moving(d.path(), false);
        let on = OnlyImage::new(l, &img).unwrap();
        assert_eq!(on.look().unwrap(), ["/dev/loop-n"]);
        assert!(!fake.autoclear.load(SeqCst), "a look changes nothing");
        on.release().await.unwrap();
        assert_ne!(*fake.bound.lock().unwrap(), Some(img));
    }

    /// Between the look and the open the number went to another image.
    #[tokio::test]
    async fn a_number_that_moved_on_is_left() {
        let d = tempfile::tempdir().unwrap();
        let (l, fake, img) = moving(d.path(), true);
        assert!(OnlyImage::new(l.clone(), &img).unwrap().look().is_err());
        assert!(!fake.autoclear.load(SeqCst));

        fake.bind(Some(img.clone()));
        let is = identity(&img).unwrap();
        assert!(unbind(&l, "/dev/loop-n", &img, is).is_err());
        assert!(!fake.autoclear.load(SeqCst));
        assert_eq!(*fake.bound.lock().unwrap(), Some(fake.other.clone()));
    }

    /// Deleted, or replaced by another file of its name: before the look and after it.
    #[tokio::test]
    async fn an_image_that_was_replaced_keeps_its_loop() {
        for (there_is_a_new_one, before) in
            [(false, true), (true, true), (false, false), (true, false)]
        {
            let d = tempfile::tempdir().unwrap();
            let (l, fake, img) = moving(d.path(), false);
            let replace = || {
                let was = d.path().join("a.img (deleted)");
                std::fs::rename(&img, &was).unwrap();
                fake.bind(Some(was));
                if there_is_a_new_one {
                    std::fs::write(&img, b"new").unwrap();
                }
            };
            let what = format!("{there_is_a_new_one} {before}");
            if before {
                replace();
                let on = OnlyImage::new(l, &img).and_then(|on| on.look());
                assert!(on.is_err(), "{what}");
            } else {
                let on = OnlyImage::new(l, &img).unwrap();
                on.look().unwrap();
                replace();
                assert!(on.release().await.is_err(), "{what}");
            }
            assert!(!fake.autoclear.load(SeqCst), "{what}");
        }
    }

    /// Whoever still has it open: an error once the wait is over, and it goes with them.
    #[tokio::test]
    async fn one_in_use_is_an_error() {
        let d = tempfile::tempdir().unwrap();
        let (mut l, fake, img) = moving(d.path(), false);
        let user = l.open("/dev/loop-n").unwrap();
        l.wait = SHORT;
        let mut on = OnlyImage::new(l, &img).unwrap();
        let e = on.release().await.unwrap_err();
        assert!(matches!(e, SubstrateError::DiskInUse { .. }), "{e}");
        assert_eq!(*fake.bound.lock().unwrap(), Some(img));
        drop(user);
        on.loops.wait = LONG;
        on.release().await.unwrap();
    }

    /// One that went with its last user is still in the kernel's list for a moment, on nothing.
    #[tokio::test]
    async fn one_that_is_going_is_waited_for() {
        let d = tempfile::tempdir().unwrap();
        let (mut l, fake, img) = moving(d.path(), false);
        *fake.bound.lock().unwrap() = None;
        l.wait = SHORT;
        let mut on = OnlyImage::new(l, &img).unwrap();
        assert!(on.look().is_err(), "before the VM's end that can't be told");
        assert!(on.release().await.is_err(), "it never went");
        on.loops.wait = LONG;
        let gone = async {
            tokio::time::sleep(Duration::from_millis(5)).await;
            fake.bind(None);
        };
        let (released, ()) = tokio::join!(on.release(), gone);
        released.unwrap();
        assert!(!fake.autoclear.load(SeqCst));
    }
}
