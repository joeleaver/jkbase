//! Which steps were taken for a VM's disk, so that no hang gets them twice from one Firecracker and no VM
//! more than a few a day. A VM that sleeps and wakes still hung has another Firecracker, and may get them
//! again within the day's. In a file by the VM's name, on a tmpfs beside the marks of the moves (`moved.rs`):
//! it outlives this server as those do, and the VM's own restarts too.
//!
//! **What can't be read or written allows nothing.** Blocks: not for a thread of the runtime's.

use crate::adoption::proc_alive_at;
use anyhow::{Context, Result, bail};
use jkbase_orch::vm::FcProcess;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use tracing::warn;

const NAME: &str = "jkbase-disk-steps-";
/// Hangs in a day that get steps, for one VM.
const A_DAY: usize = 3;
const DAY: u64 = 86_400;
pub(super) const HAD_THEM: &str = "this hang had its steps";
/// The last line, once the VM was well after its steps.
const OVER: &str = "over";

pub(crate) struct Ledger {
    dir: PathBuf,
}

/// One hang that got steps.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Hang {
    unix: u64,
    pid: u32,
    starttime: u64,
}

impl Hang {
    fn is_today(&self, now: u64) -> bool {
        now.saturating_sub(self.unix) < DAY
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Page {
    /// The last one last.
    hangs: Vec<Hang>,
    is_over: bool,
}

impl Page {
    fn parse(text: &str) -> Result<Self> {
        let mut page = Self::default();
        for line in text.lines() {
            if line == OVER {
                page.is_over = true;
                continue;
            }
            let mut numbers = line.split(' ');
            let mut next = || numbers.next().context("a number is missing");
            page.hangs.push(Hang {
                unix: next()?.parse()?,
                pid: next()?.parse()?,
                starttime: next()?.parse()?,
            });
            page.is_over = false;
        }
        Ok(page)
    }

    fn text(&self) -> String {
        let line = |h: &Hang| format!("{} {} {}\n", h.unix, h.pid, h.starttime);
        let mut text: String = self.hangs.iter().map(line).collect();
        if self.is_over {
            text.push_str(OVER);
            text.push('\n');
        }
        text
    }

    fn refuses(&self, fc: &FcProcess, now: u64) -> Option<&'static str> {
        let same = |h: &Hang| (h.pid, h.starttime) == (fc.pid, fc.starttime);
        if !self.is_over && self.hangs.last().is_some_and(same) {
            return Some(HAD_THEM);
        }
        let today = self.hangs.iter().filter(|h| h.is_today(now)).count();
        (today >= A_DAY).then_some("the VM had its steps for today")
    }
}

impl Ledger {
    pub(super) fn new(dir: &Path) -> Self {
        Self { dir: dir.into() }
    }

    fn file(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{NAME}{id}"))
    }

    fn page(&self, id: &str) -> Result<Page> {
        match std::fs::read_to_string(self.file(id)) {
            Ok(text) => Page::parse(&text),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Page::default()),
            Err(e) => Err(e.into()),
        }
    }

    /// Whole or not at all: half a page could allow too much.
    fn write(&self, id: &str, page: &Page) -> Result<()> {
        let new = self.dir.join(format!(".{NAME}{id}.new"));
        std::fs::write(&new, page.text())?;
        std::fs::rename(&new, self.file(id))?;
        Ok(())
    }

    /// Why `id` gets no steps now, if it doesn't.
    pub(super) fn refuses(&self, id: &str, fc: &FcProcess, now: u64) -> Option<&'static str> {
        match self.page(id) {
            Ok(page) => page.refuses(fc, now),
            Err(_) => Some("what was done before can't be read"),
        }
    }

    /// The first step is about to be taken. An error: it must not be.
    pub(super) fn begin(&self, id: &str, fc: &FcProcess, now: u64) -> Result<()> {
        let mut page = self.page(id).context("what was done before")?;
        if let Some(why) = page.refuses(fc, now) {
            bail!("{why}");
        }
        page.hangs.retain(|h| h.is_today(now));
        page.hangs.push(Hang {
            unix: now,
            pid: fc.pid,
            starttime: fc.starttime,
        });
        page.is_over = false;
        self.write(id, &page).context("note the step")
    }

    /// The VM's disk answers: the next hang is another one.
    pub(super) fn over(&self, id: &str) {
        let noted = self.page(id).and_then(|mut page| {
            if page.hangs.is_empty() || page.is_over {
                return Ok(());
            }
            page.is_over = true;
            self.write(id, &page)
        });
        if let Err(e) = noted {
            warn!(vm = %id, error = %format!("{e:#}"), "disk check: that a hang is over isn't noted, so the next one gets no steps");
        }
    }
}

/// The VMs in `dir`'s pages whose last steps were for a Firecracker that runs still: a server that died in
/// a step may have left it paused. Removes the pages that say nothing any more.
pub(crate) fn left(dir: &Path, now: u64) -> std::io::Result<Vec<String>> {
    let mut ids = vec![];
    for f in std::fs::read_dir(dir)? {
        let name = f?.file_name();
        let Some(id) = name.to_str().and_then(|n| n.strip_prefix(NAME)) else {
            continue;
        };
        let ledger = Ledger::new(dir);
        // One that can't be read stays, and allows nothing.
        let Ok(page) = ledger.page(id) else {
            continue;
        };
        let last = page.hangs.last();
        if last.is_some_and(|h| proc_alive_at(h.pid, h.starttime)) {
            ids.push(id.to_string());
        } else if !page.hangs.iter().any(|h| h.is_today(now))
            && let Err(e) = std::fs::remove_file(ledger.file(id))
        {
            // The others are still to be told of.
            warn!(vm = %id, error = %e, "disk check: an old page of steps stays");
        }
    }
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_000_000_000;

    fn fc(pid: u32) -> FcProcess {
        FcProcess { pid, starttime: 7 }
    }

    #[test]
    fn once_for_a_hang_and_three_times_a_day_whoever_restarts() {
        let dir = tempfile::tempdir().unwrap();
        // Each time as a server that just started.
        let ledger = || Ledger::new(dir.path());
        ledger().over("shop");
        assert!(!ledger().file("shop").exists());
        ledger().begin("shop", &fc(1), NOW).unwrap();
        assert!(ledger().refuses("shop", &fc(1), NOW + 2 * DAY).is_some());
        assert!(ledger().begin("shop", &fc(1), NOW).is_err());
        assert_eq!(ledger().refuses("shop.db", &fc(1), NOW), None);
        ledger().over("shop");
        ledger().begin("shop", &fc(1), NOW + 1).unwrap();
        // The VM started anew.
        ledger().begin("shop", &fc(2), NOW + 2).unwrap();
        ledger().over("shop");
        for pid in [2, 3] {
            assert!(ledger().begin("shop", &fc(pid), NOW + DAY - 1).is_err());
        }
        ledger().begin("shop", &fc(3), NOW + DAY).unwrap();
        assert!(ledger().begin("shop", &fc(4), NOW + DAY).is_err());
    }

    #[test]
    fn what_cant_be_read_or_noted_allows_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(dir.path());
        for text in ["1 2", "x", "1 2 y\nover\n"] {
            std::fs::write(ledger.file("shop"), text).unwrap();
            ledger.over("shop");
            assert!(ledger.refuses("shop", &fc(1), NOW).is_some());
            assert!(ledger.begin("shop", &fc(1), NOW).is_err());
        }
        let nowhere = Ledger::new(Path::new("/nonexistent"));
        assert!(nowhere.begin("shop", &fc(1), NOW).is_err());
    }

    #[test]
    fn only_a_page_that_says_nothing_any_more_goes() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(dir.path());
        let me = std::process::id();
        let runs = FcProcess {
            pid: me,
            starttime: crate::adoption::proc_starttime(me).unwrap(),
        };
        ledger.begin("runs", &runs, NOW - 3 * DAY).unwrap();
        ledger.begin("gone", &fc(me), NOW - DAY).unwrap();
        ledger.begin("today", &fc(me), NOW).unwrap();
        std::fs::write(ledger.file("odd"), "?").unwrap();
        std::fs::write(dir.path().join("another"), "").unwrap();
        assert_eq!(left(dir.path(), NOW).unwrap(), ["runs"]);
        let stays = |id| ledger.file(id).exists();
        assert!(stays("runs") && stays("today") && stays("odd") && !stays("gone"));
    }
}
