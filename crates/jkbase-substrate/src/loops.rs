//! Which loop devices the kernel has bound to a disk image, and the wait until there are none.
//!
//! The rule: **an image gets a new loop only once no other loop is bound to it.** The kernel
//! unbinds a loop when its last user has closed it, and writes the loop's cached pages first. So
//! no loop means that nobody has the disk any more and that the image holds all they wrote,
//! whatever our own records say.
//!
//! The second rule: **a loop's number is acted on only while the loop is held open and seen to be
//! this disk's** (`loop_dev.rs`). While it is held it stays this disk's, so what was seen is what
//! is acted on.

use crate::loop_dev::{Held, Kernel, Linux};
use crate::{Result, SubstrateError};
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

/// How long an attach waits for the disk's last user to let go. Normally there is none and it
/// doesn't wait at all.
const LET_GO_WAIT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(10);

#[derive(Clone)]
pub(crate) struct Loops {
    /// `/sys/block`, except in tests.
    sys_block: PathBuf,
    pub(crate) wait: Duration,
    kernel: Arc<dyn Kernel>,
}

/// Keeps a loop, and so its number, bound to its image until dropped. Close it with [`Pin::close`]. Also
/// a copy's live device, which can't be removed then (`pins.rs`).
pub(crate) struct Pin(Box<dyn Held>);

impl Pin {
    /// Off the async threads: the last to close a loop writes its pages back. It goes on whether or
    /// not anybody waits.
    ///
    /// `write_out`: write them first, whoever else has the loop open. udev looks into a loop whose
    /// writer has closed it, and would otherwise leave them to the next one who closes it. Only once
    /// the writer is dead: a live one keeps making more.
    pub(crate) fn close(all: Vec<(PathBuf, Pin)>, write_out: bool) -> Closing {
        let (closed, closing) = watch::channel(None);
        tokio::task::spawn_blocking(move || {
            for (_, Pin(held)) in all {
                if write_out && let Err(e) = held.write_out() {
                    // An old error can end it before it began: nothing may be left for a later close.
                    let _ = held.write_out();
                    let _ = closed.send(Some(e.to_string()));
                }
            }
            drop(closed);
        });
        Closing(closing)
    }

    /// The loop stays bound when its last user closes it, unless that is asked for again.
    pub(crate) fn stay(&self) -> Result<()> {
        Ok(self.0.stay()?)
    }

    /// The file it is on, by device and inode number.
    pub(crate) fn backing(&self) -> Result<(u64, u64)> {
        Ok(self.0.backing()?)
    }

    /// Unbind it when its last user closes it.
    pub(crate) fn clear(&self) -> Result<()> {
        Ok(self.0.clear()?)
    }
}

/// The [`Pin`]s of a disk being closed.
#[derive(Clone)]
pub(crate) struct Closing(watch::Receiver<Option<String>>);

impl Closing {
    /// Until it is closed. `Err`: something written since it was opened never got to the image.
    pub(crate) async fn done(&mut self) -> std::result::Result<(), String> {
        while self.0.changed().await.is_ok() {}
        self.0.borrow().clone().map_or(Ok(()), Err)
    }

    pub(crate) fn is(&self, other: &Self) -> bool {
        self.0.same_channel(&other.0)
    }
}

impl Loops {
    pub(crate) fn new() -> Self {
        Self {
            sys_block: PathBuf::from("/sys/block"),
            wait: LET_GO_WAIT,
            kernel: Arc::new(Linux),
        }
    }

    /// The loops bound to `img`, as `/dev/loopN`. The kernel names each loop's file by its present
    /// path; the file there is compared by device and inode number. No loop is opened: the one who
    /// closes a loop last writes its pages back, and that stays with the disk's own users.
    ///
    /// Fails closed: what can't be read is an error, not "none".
    pub(crate) fn bound_to(&self, img: &Path) -> Result<Vec<String>> {
        let want = identity(img)?;
        self.those(|file| names(Path::new(file), img, Some(want)))
    }

    /// The loops bound to `img` or, there or not, to one that was there before it: whoever runs on
    /// one of those has a disk of that name open.
    pub(crate) fn using(&self, img: &Path) -> Result<Vec<String>> {
        let want = match identity(img) {
            Ok(i) => Some(i),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let before = deleted(img)?;
        self.those(|file| Path::new(file) == before || names(Path::new(file), img, want))
    }

    /// The loops whose file, by the kernel's name for it, is `ours`.
    fn those(&self, ours: impl Fn(&str) -> bool) -> Result<Vec<String>> {
        let mut bound = Vec::new();
        for entry in std::fs::read_dir(&self.sys_block)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with("loop") {
                continue;
            }
            let dev = format!("/dev/{name}");
            let Some(file) = self.backing_file(&dev)? else {
                continue;
            };
            if ours(&file) {
                bound.push(dev);
            }
        }
        Ok(bound)
    }

    /// Wait until no loop is bound to `img`, asking the kernel to unbind those that are: one that
    /// nobody uses (left by a crash) goes at once, one in use when its last user closes it.
    /// [`SubstrateError::DiskInUse`] if one is still there after the wait.
    ///
    /// Loops that `pass` are left out: nobody writes to them.
    pub(crate) async fn let_go(
        &self,
        id: &str,
        img: &Path,
        pass: &(dyn Fn(&str) -> bool + Sync),
    ) -> Result<()> {
        let mut bound = Vec::new();
        let gone = async {
            let mut asked: Vec<String> = Vec::new();
            loop {
                bound = self.bound_to(img)?;
                bound.retain(|dev| !pass(dev));
                if bound.is_empty() {
                    return Ok(());
                }
                let before = asked.len();
                let mut others = Vec::new();
                for dev in &bound {
                    if asked.contains(dev) {
                        continue;
                    }
                    match self.unbind(dev, img).await {
                        Ok(true) => asked.push(dev.clone()),
                        Ok(false) => others.push(dev.clone()),
                        // Also a loop that is just being unbound: look again.
                        Err(_) => {}
                    }
                }
                bound.retain(|dev| !others.contains(dev));
                if bound.is_empty() {
                    return Ok(());
                }
                if asked.len() == before {
                    tokio::time::sleep(POLL).await;
                }
            }
        };
        // Bounds the unbinding too: whoever closes the loop last waits for its pages.
        match tokio::time::timeout(self.wait, gone).await {
            Ok(done) => done,
            Err(_) => Err(SubstrateError::DiskInUse {
                scope: id.to_string(),
                by: bound.join(", "),
                waited: self.wait,
            }),
        }
    }

    /// Hold `dev`, just bound to `img`, open. An error if it is no longer `img`'s.
    pub(crate) async fn pin(&self, dev: &str, img: &Path) -> Result<Pin> {
        let (l, d, i) = (self.clone(), dev.to_string(), img.to_path_buf());
        blocking(move || l.pin_now(&d, &i)).await
    }

    /// [`pin`](Self::pin) for a thread that may wait.
    pub(crate) fn pin_now(&self, dev: &str, img: &Path) -> Result<Pin> {
        let held = self.kernel.open(dev)?;
        if held.backing()? == identity(img)? {
            return Ok(Pin(held));
        }
        Err(SubstrateError::Backend(format!(
            "{dev} is not bound to {}",
            img.display()
        )))
    }

    /// Hold a device open whose number the caller then checks.
    pub(crate) fn open(&self, dev: &str) -> Result<Pin> {
        Ok(Pin(self.kernel.open(dev)?))
    }

    /// Unbind `dev`, which a record says is `img`'s, if that is still so. The image may be deleted.
    /// `false` if the loop is free or another image's.
    pub(crate) async fn release(&self, dev: &str, img: &Path) -> Result<bool> {
        // Look before opening, as in [`bound_to`](Self::bound_to).
        let Some(file) = self.backing_file(dev)? else {
            return Ok(false);
        };
        let file = Path::new(&file);
        if file != deleted(img)? && !names(file, img, identity(img).ok()) {
            return Ok(false);
        }
        self.unbind(dev, img).await
    }

    /// Unbind `dev` if it is `img`'s: at once if nobody has it open, else when its last user closes
    /// it. `false` if it is another image's. Whose it is, is read and acted on through one open
    /// descriptor.
    async fn unbind(&self, dev: &str, img: &Path) -> Result<bool> {
        let (l, dev, img) = (self.clone(), dev.to_string(), img.to_path_buf());
        blocking(move || l.unbind_now(&dev, &img)).await
    }

    /// [`unbind`](Self::unbind) for a thread that may wait.
    pub(crate) fn unbind_now(&self, dev: &str, img: &Path) -> Result<bool> {
        let held = self.kernel.open(dev)?;
        let bound = held.backing()?;
        let ours = match identity(img) {
            Ok(want) if want == bound => true,
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
            // This disk's own image of before: deleted, or replaced.
            _ => self.backing_file(dev)?.map(PathBuf::from) == Some(deleted(img)?),
        };
        if ours {
            held.clear()?;
        }
        Ok(ours)
    }

    /// The kernel's name for the file `dev` is bound to; `None` if to none (or no loop at all).
    pub(crate) fn backing_file(&self, dev: &str) -> Result<Option<String>> {
        let Some(name) = dev.strip_prefix("/dev/").filter(|n| n.starts_with("loop")) else {
            return Ok(None);
        };
        match std::fs::read_to_string(self.sys_block.join(name).join("loop/backing_file")) {
            Ok(f) => Ok(Some(f.strip_suffix('\n').unwrap_or(&f).to_string())),
            // Not bound, or unbound while we looked.
            Err(e) if e.kind() == ErrorKind::NotFound || e.raw_os_error() == Some(ENODEV) => {
                Ok(None)
            }
            Err(e) => Err(e.into()),
        }
    }
}

const ENODEV: i32 = 19;

/// Whether `file`, the kernel's name for a loop's file, is `img` (`want`: its identity).
pub(crate) fn names(file: &Path, img: &Path, want: Option<(u64, u64)>) -> bool {
    match identity(file) {
        Ok(is) => Some(is) == want,
        // A path that leads nowhere from here (a deleted file's ends in " (deleted)", so it isn't
        // the image, which exists): go by the name, which carries the disk's id.
        Err(_) => file.file_name().is_some() && file.file_name() == img.file_name(),
    }
}

pub(crate) fn identity(img: &Path) -> std::io::Result<(u64, u64)> {
    std::fs::metadata(img).map(|m| (m.dev(), m.ino()))
}

/// What the kernel calls `img` once it is deleted, also if its directory went with it.
pub(crate) fn deleted(img: &Path) -> Result<PathBuf> {
    let (Some(dir), Some(name)) = (img.parent(), img.file_name()) else {
        return Err(SubstrateError::Backend(format!(
            "no image: {}",
            img.display()
        )));
    };
    let mut name = name.to_os_string();
    name.push(" (deleted)");
    let dir = match (std::fs::canonicalize(dir), dir.parent(), dir.file_name()) {
        (Err(e), Some(above), Some(of)) if e.kind() == ErrorKind::NotFound => {
            std::fs::canonicalize(above)?.join(of)
        }
        (dir, ..) => dir?,
    };
    Ok(dir.join(name))
}

/// Opening, unbinding and closing a loop can wait for its pages.
pub(crate) async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| SubstrateError::Backend(format!("loop device: {e}")))?
}

/// Unbind every loop bound to `img`, which belongs to no project any more.
pub async fn release_image(img: &Path) -> Result<()> {
    let loops = Loops::new();
    for dev in loops.bound_to(img)? {
        let _ = loops.unbind(&dev, img).await;
    }
    Ok(())
}

/// The loops bound to `img`, or to one of its name that is deleted or replaced, as `/dev/loopN`. For
/// one who means to put another image there: that takes nobody using either. Fails closed.
pub fn loops_using(img: &Path) -> Result<Vec<String>> {
    Loops::new().using(img)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};

    /// A `/sys/block` with loops bound to the given files. The names can't be real devices. The
    /// waits are short.
    pub(crate) fn sys(dir: &Path, loops: &[(&str, &str)]) -> Loops {
        let sys_block = dir.join("sys");
        std::fs::create_dir_all(sys_block.join("sda")).unwrap();
        std::fs::create_dir_all(sys_block.join("loop-none")).unwrap();
        for (name, file) in loops {
            let l = sys_block.join(name).join("loop");
            std::fs::create_dir_all(&l).unwrap();
            std::fs::write(l.join("backing_file"), format!("{file}\n")).unwrap();
        }
        Loops {
            sys_block,
            wait: Duration::from_millis(20),
            kernel: Arc::new(Linux),
        }
    }

    /// One loop, as the kernel would run it. Its number moves on to `other` as soon as the kernel's
    /// rules allow.
    pub(crate) struct Fake {
        backing_file: PathBuf,
        pub(crate) bound: Mutex<Option<PathBuf>>,
        pub(crate) other: PathBuf,
        pub(crate) users: AtomicUsize,
        /// Move on between the look and the open.
        early: bool,
        pub(crate) autoclear: AtomicBool,
        /// Its pages are being written for as long as somebody holds this.
        pub(crate) pages: Mutex<()>,
        pub(crate) written: AtomicUsize,
        /// No room for them.
        pub(crate) full: AtomicBool,
        /// For the first of them only.
        pub(crate) fails_once: AtomicBool,
    }

    impl Fake {
        pub(crate) fn move_on(&self) {
            if self.users.load(SeqCst) == 0 {
                self.bind(Some(self.other.clone()));
            }
        }
        pub(crate) fn bind(&self, to: Option<PathBuf>) {
            let name = to.as_ref().map(|p| p.display().to_string());
            std::fs::write(&self.backing_file, name.unwrap_or_default()).unwrap();
            *self.bound.lock().unwrap() = to;
        }
    }

    struct FakeHeld(Arc<Fake>);

    struct FakeKernel(Arc<Fake>);

    impl Kernel for FakeKernel {
        fn open(&self, _: &str) -> std::io::Result<Box<dyn Held>> {
            if self.0.early {
                self.0.move_on();
            }
            self.0.users.fetch_add(1, SeqCst);
            Ok(Box::new(FakeHeld(self.0.clone())))
        }
    }

    impl Held for FakeHeld {
        fn backing(&self) -> std::io::Result<(u64, u64)> {
            let bound = self.0.bound.lock().unwrap().clone();
            let is = identity(&bound.ok_or(std::io::Error::from_raw_os_error(6))?);
            self.0.move_on();
            is
        }
        fn clear(&self) -> std::io::Result<()> {
            self.0.move_on();
            self.0.autoclear.store(true, SeqCst);
            Ok(())
        }
        fn stay(&self) -> std::io::Result<()> {
            self.0.autoclear.store(false, SeqCst);
            Ok(())
        }
        fn write_out(&self) -> std::io::Result<()> {
            let _written = self.0.pages.lock().unwrap();
            self.0.written.fetch_add(1, SeqCst);
            if self.0.fails_once.swap(false, SeqCst) || self.0.full.load(SeqCst) {
                return Err(std::io::ErrorKind::StorageFull.into());
            }
            Ok(())
        }
    }

    impl Drop for FakeHeld {
        fn drop(&mut self) {
            if self.0.users.fetch_sub(1, SeqCst) == 1 && self.0.autoclear.load(SeqCst) {
                self.0.bind(None);
            }
        }
    }

    /// `/dev/loop-n` bound to `a.img`; `b.img` is the other disk's.
    pub(crate) fn moving(d: &Path, early: bool) -> (Loops, Arc<Fake>, PathBuf) {
        let (img, other) = (d.join("a.img"), d.join("b.img"));
        std::fs::write(&img, b"").unwrap();
        std::fs::write(&other, b"").unwrap();
        let mut l = sys(d, &[("loop-n", &img.to_string_lossy())]);
        let fake = Arc::new(Fake {
            backing_file: l.sys_block.join("loop-n/loop/backing_file"),
            bound: Mutex::new(Some(img.clone())),
            other,
            users: AtomicUsize::new(0),
            early,
            autoclear: AtomicBool::new(false),
            pages: Mutex::default(),
            written: AtomicUsize::new(0),
            full: AtomicBool::new(false),
            fails_once: AtomicBool::new(false),
        });
        l.kernel = Arc::new(FakeKernel(fake.clone()));
        // Nothing here waits for a loop to go, so a busy machine must not run into the limit.
        l.wait = Duration::from_secs(30);
        (l, fake, img)
    }

    /// A number that is another disk's by the time the loop is open stays that disk's.
    #[tokio::test]
    async fn a_number_given_to_another_disk_is_left_alone() {
        let d = dir("reused");
        for by_record in [true, false] {
            let (l, fake, img) = moving(&d, true);
            if by_record {
                assert!(!l.release("/dev/loop-n", &img).await.unwrap());
            } else {
                l.let_go("a", &img, &|_| false).await.unwrap();
            }
            let bound = fake.bound.lock().unwrap().clone();
            assert_eq!(bound, Some(fake.other.clone()), "by_record: {by_record}");
            assert!(
                !fake.autoclear.load(SeqCst),
                "asked to unbind the other disk's loop"
            );
        }
        let (l, _, img) = moving(&d, true);
        assert!(
            l.pin("/dev/loop-n", &img).await.is_err(),
            "pinned another disk's loop"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    /// While the loop is held, the number stays this disk's.
    #[tokio::test]
    async fn a_held_number_stays_this_disks() {
        let d = dir("held");
        let (l, fake, img) = moving(&d, false);
        let pin = l.pin("/dev/loop-n", &img).await.unwrap();
        fake.move_on();
        assert_eq!(*fake.bound.lock().unwrap(), Some(img.clone()));
        Pin::close(vec![("/dev/loop-n".into(), pin)], false)
            .done()
            .await
            .unwrap();
        assert!(l.release("/dev/loop-n", &img).await.unwrap());
        assert_eq!(*fake.bound.lock().unwrap(), None, "still bound");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A deleted project's image is gone, and its loop with it; a deleted image of the same name
    /// elsewhere is not this disk's.
    #[tokio::test]
    async fn a_deleted_images_loop_is_released() {
        let d = dir("deleted");
        for (dir, ours) in [(d.clone(), true), (d.join("elsewhere"), false)] {
            let (l, fake, img) = moving(&d, false);
            std::fs::remove_file(&img).unwrap();
            let name = std::fs::canonicalize(&d)
                .unwrap()
                .join(dir)
                .join("a.img (deleted)");
            std::fs::write(&fake.backing_file, format!("{}\n", name.display())).unwrap();
            // The kernel still knows the file; the fake needs one to ask about.
            *fake.bound.lock().unwrap() = Some(fake.other.clone());
            assert_eq!(l.release("/dev/loop-n", &img).await.unwrap(), ours);
            assert_eq!(fake.autoclear.load(SeqCst), ours);
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    pub(crate) fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("jkb-loops-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn finds_the_image_by_inode_whatever_its_path() {
        let d = dir("inode");
        let (img, other) = (d.join("a.img"), d.join("b.img"));
        std::fs::write(&img, b"").unwrap();
        std::fs::write(&other, b"").unwrap();
        std::os::unix::fs::symlink(&d, d.join("link")).unwrap();
        let s = |p: &Path| p.to_string_lossy().into_owned();
        let l = sys(
            &d,
            &[
                ("loop-same", &s(&img)),
                ("loop-linked", &s(&d.join("link/a.img"))),
                ("loop-other", &s(&other)),
                ("loop-deleted", &format!("{} (deleted)", s(&img))),
                ("loop-elsewhere", "/nowhere/a.img"),
                ("loop-elsewhere-other", "/nowhere/b.img"),
                ("loop-unbound", ""),
            ],
        );
        let mut got = l.bound_to(&img).unwrap();
        got.sort();
        assert_eq!(
            got,
            ["/dev/loop-elsewhere", "/dev/loop-linked", "/dev/loop-same"]
        );
        let using = |img: &Path| {
            let mut got = l.using(img).unwrap();
            got.sort();
            got
        };
        got.insert(0, "/dev/loop-deleted".into());
        assert_eq!(using(&img), got);
        // Deleted, it may still be a running VM's.
        std::fs::remove_file(&img).unwrap();
        assert_eq!(
            using(&img),
            [
                "/dev/loop-deleted",
                "/dev/loop-elsewhere",
                "/dev/loop-linked",
                "/dev/loop-same"
            ]
        );
        assert!(using(&d.join("c.img")).is_empty());
        std::fs::write(&img, b"").unwrap();
        // An unreadable list is an error, never "nobody".
        std::fs::remove_dir_all(&l.sys_block).unwrap();
        assert!(l.bound_to(&img).is_err());
        assert!(l.using(&img).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn waits_until_the_loop_is_gone_and_only_so_long() {
        let d = dir("wait");
        let img = d.join("a.img");
        std::fs::write(&img, b"").unwrap();
        let mut l = sys(&d, &[("loop-held", &img.to_string_lossy())]);
        match l.let_go("a", &img, &|_| false).await {
            Err(SubstrateError::DiskInUse { scope, by, .. }) => {
                assert_eq!((scope.as_str(), by.as_str()), ("a", "/dev/loop-held"));
            }
            other => panic!("{other:?}"),
        }
        l.wait = Duration::from_secs(30);
        let held = l.sys_block.join("loop-held/loop");
        let gone = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            std::fs::remove_dir_all(held).unwrap();
        });
        l.let_go("a", &img, &|_| false).await.unwrap();
        assert!(gone.is_finished(), "went ahead before the loop was gone");
        let _ = std::fs::remove_dir_all(&d);
    }
}
