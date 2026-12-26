//! The job's lanes, side by side on its one thread, sharing its one read limit
//! ([`jkbase_pace::ReadLimit`], `read_limit_mb_per_s`).
//!
//! 1. **Databases**: whatever is queued, as it is offered, the smallest first, but for what waited
//!    too long ([`super::queue`]).
//! 2. **Files**: a round of [`super::files_round`], then a pause of [`TICK`].
//! 3. **Copies**: what is late or waiting is said, then a round of [`super::files_copy`], retire
//!    notes, and the control store ([`super::control_copy`]). It comes every [`TICK`], and when
//!    another lane has something for it.
//! 4. **Small disks** and
//! 5. **large ones**, only with `offer_disk_backups`: apps' data disks, one at a time in each
//!    ([`super::disk_round`]), and never two of them frozen at once. A disk is read at a pace of its own,
//!    outside the limit; what is sealed of it is hashed and uploaded under it.
//!
//! **Why not one after the other.** Under the limit time is what each byte costs: a database of
//! 20 GB is read for hours, and the first round of files too. In one line the hourly copies would
//! wait for all of that. The limit hands out small slices in the order they are asked for, so of
//! `n` lanes reading at once each gets a `n`th: another lane's work can slow the copies to a
//! third, or a fifth while a small disk and a large one are uploaded, never stop them.
//!
//! **What it takes.** A byte sent is read about three times (sealed from its source, the sealed
//! file hashed, then uploaded), so a GB that doesn't compress counts 3 GB: 10 minutes at 5 MB/s
//! alone, half an hour with two other lanes busy, 50 minutes with all four. A sealed GB of a disk
//! counts 2 GB. An index is read about twice more, ahead of its snapshot and to sort its parts: up to
//! 6 GB for each, an hour at a third of 5 MB/s. So hourly copies stay within their hour while the indexes changed in it, and the control store, come to
//! about half a GB together. Each object file counts a fixed amount besides, for the disk writes its
//! commits cost (`file_charge_mb`). Nothing is dropped for being slow but an index copy
//! ([`super::files_copy`]): a large database takes as long as it takes.
//!
//! **Within a lane things still wait.** The smallest database first, so the many don't wait for
//! the one; one that has waited 12 hours goes before them all, longest first, or smaller ones could
//! put it off for good ([`super::queue`]). With more to send than the lane can, everyone's is late.
//! One on its way isn't stopped for another. A round of files, and one of copies, is shared by owner.
//!
//! **Room in the work dir** is for all of them at once: the largest database and the largest object
//! segment, each sealed; and of the copies, a staged index with its sorted parts for each half done
//! ([`super::files_copy::MAX_PAUSED`]) and one more, and one sealed file; and a sealed disk from each of those
//! lanes. Nothing checks for it: a lane that runs out fails its send and tries again later. Only a
//! disk's copy looks first, and while it is made, as it may take the most and its snapshot's area
//! besides ([`super::disk_copy`]); the other lane's sealed disk is there in full by then.
//!
//! **Stopping.** Nothing waits for the job when the server stops, so a wait for the limit holds up
//! nothing; what it left in the work dir goes at the next start.
//!
//! [`TICK`]: super::TICK

use super::worker::Worker;
use tokio::time::{sleep, timeout};

impl Worker {
    /// All of them, for as long as the server runs.
    pub(crate) async fn run(&self) {
        let disks = async {
            if self.setup.offer_disk_backups {
                self.disks().await;
            }
        };
        tokio::join!(self.databases(), self.files(), self.copies(), disks);
    }

    async fn databases(&self) {
        loop {
            // The tick is for copies that stayed queued because the bucket's lock was wrong.
            let _ = timeout(self.tick, self.queue().wait()).await;
            if self.check_locks().await {
                self.send_databases().await;
            }
            if self.dirty.get() {
                self.copies_wanted.notify_one();
            }
        }
    }

    async fn files(&self) {
        loop {
            sleep(self.tick).await;
            if self.check_locks().await {
                self.send_files().await;
                // First copies wait for this round, new data keys for the control store.
                self.copies_wanted.notify_one();
            }
        }
    }

    async fn copies(&self) {
        loop {
            let _ = timeout(self.tick, self.copies_wanted.notified()).await;
            if self.report_and_check().await {
                self.copies_and_control().await;
            }
        }
    }
}

#[cfg(test)]
#[path = "lanes_tests.rs"]
mod tests;
