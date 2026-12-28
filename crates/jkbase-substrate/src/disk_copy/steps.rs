//! What a move asks of the devices, step by step. No step here pauses anything: each says in which
//! state of the VM it is called. An error before the VM's `PATCH` means: don't move.

use super::*;
use crate::page_cache::{empty, pages};

const EMPTY_WAIT: Duration = Duration::from_secs(10);
/// How long a pause waits for the loop the VM left to be gone.
const GONE_WAIT: Duration = Duration::from_millis(100);

/// The move from loop A to the live device, whose pause is the moment of the copy.
pub struct There<'a> {
    d: &'a CopyDevices,
    doubt: &'a Doubt,
    dev: String,
    /// Loop A, held from before the move until it is unbound: its number can't become another's.
    a: Option<File>,
    live: File,
}

/// The move from the live device on to loop B, back or into a hibernation.
pub struct Back<'a> {
    d: &'a CopyDevices,
    doubt: &'a Doubt,
    live: File,
}

/// In the pause: the device the VM leaves has no unwritten page, the one it goes to no page at all.
/// Any reader brings pages in, and there they would go stale.
fn ready(from: &File, to: &File, doubt: &Doubt) -> Result<()> {
    doubt.push(from)?;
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
    pub fn there<'a>(&'a self, from: &Path, doubt: &'a Doubt) -> Result<There<'a>> {
        if !matches!(*self.view(), View::NotYet) {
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
        doubt.push_ahead(&a)?;
        empty(&live, EMPTY_WAIT)?;
        Ok(There {
            d: self,
            doubt,
            dev,
            a: Some(a),
            live,
        })
    }

    /// App running on the live device: loop B must be the only loop, so one that is left (loop A,
    /// slow to go) is asked to go again. The frozen view must have been dropped, as writes through
    /// loop B pass it by.
    pub fn back<'a>(&'a self, doubt: &'a Doubt) -> Result<Back<'a>> {
        if self.snapshot().is_some() {
            return err("the frozen view is still there");
        }
        self.check_live()?;
        for dev in self.others()? {
            // Whose the loop is, is seen and acted on through one open descriptor.
            self.loops.unbind_now(&dev, &self.img)?;
        }
        self.alone()?;
        let live = File::open(&self.node)?;
        doubt.push_ahead(&live)?;
        empty(&self.b.held, EMPTY_WAIT)?;
        Ok(Back {
            d: self,
            doubt,
            live,
        })
    }
}

impl CopyDevices {
    /// VM paused on the live device and falling asleep: the move on to loop B. Nothing is written there
    /// unless it gets up again, so the frozen view's reader reads on. If it does get up, the view goes
    /// first ([`end_view`](Self::end_view)).
    pub fn asleep<'a>(&'a self, doubt: &'a Doubt) -> Result<Back<'a>> {
        self.check_live()?;
        let live = File::open(&self.node)?;
        doubt.push_ahead(&live)?;
        empty(&self.b.held, doubt.at_most(EMPTY_WAIT))?;
        doubt.go_on()?;
        Ok(Back {
            d: self,
            doubt,
            live,
        })
    }
}

/// Whether the wait for loop `a`'s end is over, and how it went: `others` are the loops on the image
/// besides B, `closed` says whether the end of one was seen, and `late` that the time is up.
fn gone(others: Result<Vec<String>>, closed: bool, a: &str, late: bool) -> Option<Result<()>> {
    let others = match others {
        Ok(others) if others.is_empty() && closed => return Some(Ok(())),
        _ if !late => return None,
        Ok(others) => others,
        Err(e) => return Some(Err(e)),
    };
    Some(match &others[..] {
        [] => err("loop A's end wasn't seen"),
        [dev] if dev == a => Err(SubstrateError::LoopHeld {
            dev: a.to_string(),
            waited: GONE_WAIT,
        }),
        // Somebody attached the image: that is no matter of a moment.
        _ => also_on(&others),
    })
}

impl There<'_> {
    /// VM running: write down what came since [`CopyDevices::there`], until `until` at most.
    pub fn ahead(&self, until: Instant) -> Result<()> {
        let a = self.a.as_ref().expect("held until the VM left");
        self.doubt.clone().until(until).push_ahead(a)
    }

    /// VM paused, still on loop A.
    pub fn ready(&self) -> Result<()> {
        ready(
            self.a.as_ref().expect("held until the VM left"),
            &self.live,
            self.doubt,
        )
    }

    /// VM paused, now on the live device: unbind loop A, and wait until nobody else can write. After
    /// an error the app is fine where it is, and the copy is void. [`SubstrateError::LoopHeld`] is the
    /// one that is worth another try at once.
    pub fn left(&mut self) -> Result<()> {
        let until = Instant::now() + GONE_WAIT;
        let a = self.a.take().expect("left only once");
        // What was closed before the pause isn't loop A's end.
        self.d.closed()?;
        loop_dev::clear(&self.dev, &a)?;
        drop(a);
        let mut closed = 0;
        loop {
            let others = self.d.others();
            // The loop's own end closes the image too, a moment after it has gone from the list. That
            // one must be seen now, or it would count against the copy later.
            closed += self.d.closed()?;
            match gone(others, closed != 0, &self.dev, Instant::now() > until) {
                Some(done) => return done,
                None => std::thread::sleep(Duration::from_micros(200)),
            }
        }
    }
}

impl Back<'_> {
    /// VM running: write down what came since [`CopyDevices::back`], until `until` at most.
    pub fn ahead(&self, until: Instant) -> Result<()> {
        self.doubt.clone().until(until).push_ahead(&self.live)
    }

    /// VM paused, still on the live device.
    pub fn ready(&self) -> Result<()> {
        ready(&self.live, &self.d.b.held, self.doubt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_loop_a_that_is_held_is_worth_a_try_at_once() {
        let on = |devs: &[&str]| Ok(devs.iter().map(|d| d.to_string()).collect::<Vec<_>>());
        let a = "/dev/loop7";
        let held = |r| matches!(r, Some(Err(SubstrateError::LoopHeld { dev, .. })) if dev == a);
        assert!(held(gone(on(&[a]), false, a, true)));
        // Its end is waited for, and so is the sight of it.
        assert!(gone(on(&[a]), false, a, false).is_none());
        assert!(gone(on(&[]), false, a, false).is_none());
        assert!(matches!(gone(on(&[]), true, a, false), Some(Ok(()))));
        let others: [Result<Vec<String>>; 4] = [
            on(&[]),
            on(&["/dev/loop8"]),
            on(&[a, "/dev/loop8"]),
            err("another image"),
        ];
        for o in others {
            let why = format!("{o:?}");
            let r = gone(o, false, a, true);
            assert!(matches!(r, Some(Err(SubstrateError::Backend(_)))), "{why}");
        }
    }
}
