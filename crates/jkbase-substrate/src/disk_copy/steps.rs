//! What a move asks of the devices, step by step. No step here pauses anything: each says in which
//! state of the VM it is called. An error before the VM's `PATCH` means: don't move.

use super::*;
use crate::page_cache::{empty, pages, push};

const EMPTY_WAIT: Duration = Duration::from_secs(10);
/// How long a pause waits for the loop the VM left to be gone.
const GONE_WAIT: Duration = Duration::from_millis(100);

/// The move from loop A to the live device, whose pause is the moment of the copy.
pub struct There<'a> {
    d: &'a CopyDevices,
    dev: String,
    /// Loop A, held from before the move until it is unbound: its number can't become another's.
    a: Option<File>,
    live: File,
}

/// The move from the live device on to loop B.
pub struct Back<'a> {
    d: &'a CopyDevices,
    live: File,
}

/// In the pause: the device the VM leaves has no unwritten page, the one it goes to no page at all.
/// Any reader brings pages in, and there they would go stale.
fn ready(from: &File, to: &File) -> Result<()> {
    push(from)?;
    let (left, next) = (pages(from)?, pages(to)?);
    if left.unwritten != 0 {
        return err(format!("{} pages are still unwritten", left.unwritten));
    }
    if next.cached != 0 {
        return err(format!("the next device has {} cached pages", next.cached));
    }
    Ok(())
}

impl CopyDevices {
    /// App running on `from`, loop A: check who is on the image, and have little left to do in the
    /// pause.
    pub fn there(&self, from: &Path) -> Result<There<'_>> {
        if !matches!(self.state().view, View::NotYet) {
            return err("these devices have had their move");
        }
        self.check_live()?;
        self.check_frozen()?;
        let dev = from.to_string_lossy().into_owned();
        if self.others()? != [dev.clone()] {
            return err(format!("not only {dev} is on the image"));
        }
        let a = File::open(from)?;
        if backing(&a)? != self.ino {
            return err(format!("{dev} is not on this image"));
        }
        if sectors(&a)? != self.frozen.sectors {
            return err(format!("{dev} has another size"));
        }
        let live = File::open(&self.node)?;
        push(&a)?;
        empty(&live, EMPTY_WAIT)?;
        Ok(There {
            d: self,
            dev,
            a: Some(a),
            live,
        })
    }

    /// App running on the live device: loop B must be the only loop, so one that is left (loop A,
    /// slow to go) is asked to go again. The frozen view must have been dropped, as writes through
    /// loop B pass it by.
    pub fn back(&self) -> Result<Back<'_>> {
        if self.state().snapshot.is_some() {
            return err("the frozen view is still there");
        }
        self.check_live()?;
        for dev in self.others()? {
            // Whose the loop is, is seen and acted on through one open descriptor.
            self.loops.unbind_now(&dev, &self.img)?;
        }
        self.alone()?;
        let live = File::open(&self.node)?;
        push(&live)?;
        empty(&self.b.held, EMPTY_WAIT)?;
        Ok(Back { d: self, live })
    }
}

impl There<'_> {
    /// VM paused, still on loop A.
    pub fn ready(&self) -> Result<()> {
        ready(self.a.as_ref().expect("held until the VM left"), &self.live)
    }

    /// VM paused, now on the live device: unbind loop A, and wait until nobody else can write. After
    /// an error the app is fine where it is, and the copy is void.
    pub fn left(&mut self) -> Result<()> {
        let until = Instant::now() + GONE_WAIT;
        let a = self.a.take().expect("left only once");
        loop_dev::clear(&self.dev, &a)?;
        drop(a);
        let mut closed = 0;
        loop {
            let alone = self.d.alone();
            // The loop's own end closes the image too, a moment after it has gone from the list. That
            // one must be seen now, or it would count against the copy later.
            closed += self.d.watch.closed()?;
            match alone {
                Ok(()) if closed != 0 => return Ok(()),
                Ok(()) if Instant::now() > until => return err("loop A's end wasn't seen"),
                Err(e) if Instant::now() > until => return Err(e),
                _ => std::thread::sleep(Duration::from_micros(200)),
            }
        }
    }
}

impl Back<'_> {
    /// VM paused, still on the live device.
    pub fn ready(&self) -> Result<()> {
        ready(&self.live, &self.d.b.held)
    }
}
