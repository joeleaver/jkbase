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

/// The loops that are on an image, each seen to be on that very file.
pub struct OnlyImage {
    loops: Loops,
    img: PathBuf,
    /// Device and inode number.
    is: (u64, u64),
    on: Vec<String>,
}

/// The loops on `img`. An error if there is no such file, or if one is on another file that has or had
/// its name. Changes nothing.
pub fn loops_on_only(img: &Path) -> Result<OnlyImage> {
    OnlyImage::look(Loops::new(), img)
}

/// What became of a loop that was to be unbound.
enum Asked {
    Yes,
    /// It can't be opened, or is bound to nothing: it may be going already.
    LookAgain,
}

impl OnlyImage {
    fn look(loops: Loops, img: &Path) -> Result<Self> {
        let is = identity(img)?;
        let on = loops.using(img)?;
        for dev in &on {
            if loops.open(dev)?.backing()? != is {
                return Err(another(dev, img));
            }
        }
        let img = img.to_path_buf();
        Ok(Self { loops, img, is, on })
    }

    /// As `/dev/loopN`.
    pub fn loops(&self) -> &[String] {
        &self.on
    }

    /// Unbind every loop that is on the image by now, and wait until there is none. An error, and that
    /// loop left as it is, if one is on any other file, whatever number or name it has.
    pub async fn release(&self) -> Result<()> {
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
        "{dev} is on another file than the one that is {} now",
        img.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loops::tests::moving;
    use std::sync::atomic::Ordering::SeqCst;

    #[tokio::test]
    async fn a_loop_on_the_very_image_goes_and_no_other() {
        let d = tempfile::tempdir().unwrap();
        let (l, fake, img) = moving(d.path(), false);
        let on = OnlyImage::look(l, &img).unwrap();
        assert_eq!(on.loops(), ["/dev/loop-n"]);
        assert!(!fake.autoclear.load(SeqCst), "a look changes nothing");
        on.release().await.unwrap();
        assert_ne!(*fake.bound.lock().unwrap(), Some(img));
    }

    /// Between the look and the open the number went to another image.
    #[tokio::test]
    async fn a_number_that_moved_on_is_left() {
        let d = tempfile::tempdir().unwrap();
        let (l, fake, img) = moving(d.path(), true);
        assert!(OnlyImage::look(l.clone(), &img).is_err());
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
                assert!(OnlyImage::look(l, &img).is_err(), "{what}");
            } else {
                let on = OnlyImage::look(l, &img).unwrap();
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
        let (l, fake, img) = moving(d.path(), false);
        let user = l.open("/dev/loop-n").unwrap();
        let on = OnlyImage::look(l, &img).unwrap();
        let e = on.release().await.unwrap_err();
        assert!(matches!(e, SubstrateError::DiskInUse { .. }), "{e}");
        assert_eq!(*fake.bound.lock().unwrap(), Some(img));
        drop(user);
        on.release().await.unwrap();
    }
}
