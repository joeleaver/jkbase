//! What the metering loop writes: a round of samples, one of every row, in one commit.

use super::*;
use jkbase_common::vm_role::base_project_id;

/// What one row used in one round of the meter.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageSample {
    /// The project's id, or that of a VM with a row of its own.
    pub row: String,
    /// The project's [`Project::generation`] when it was sampled.
    pub generation: Option<String>,
    pub cpu_jiffies: u64,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    /// The gauge now, not a delta.
    pub storage_bytes: u64,
    pub warm_seconds: u64,
    /// [`UsageBucket::storage_download_bytes`].
    pub storage_download_bytes: u64,
}

impl UsageSample {
    pub fn is_zero(&self) -> bool {
        let Self {
            row: _,
            generation: _,
            cpu_jiffies,
            rx_bytes,
            tx_bytes,
            storage_bytes,
            warm_seconds,
            storage_download_bytes,
        } = self;
        [
            cpu_jiffies,
            rx_bytes,
            tx_bytes,
            storage_bytes,
            warm_seconds,
            storage_download_bytes,
        ]
        .into_iter()
        .all(|n| *n == 0)
    }

    /// Add it to its row's bucket for the hour. A bucket that can't be read stays as it is.
    pub(super) fn add_to(
        &self,
        usage: &mut redb::Table<&str, &[u8]>,
        hour_epoch: u64,
        elapsed_secs: u64,
    ) -> Result<()> {
        let key = Store::usage_key(&self.row, hour_epoch);
        let mut bucket: UsageBucket = match usage.get(key.as_str())? {
            Some(bytes) => serde_json::from_slice(bytes.value())?,
            None => UsageBucket {
                project_id: self.row.clone(),
                hour_epoch,
                ..Default::default()
            },
        };
        let stored = self.storage_bytes.saturating_mul(elapsed_secs);
        for (sum, more) in [
            (&mut bucket.cpu_jiffies, self.cpu_jiffies),
            (&mut bucket.rx_bytes, self.rx_bytes),
            (&mut bucket.tx_bytes, self.tx_bytes),
            (&mut bucket.storage_byte_seconds, stored),
            (&mut bucket.warm_seconds, self.warm_seconds),
            (
                &mut bucket.storage_download_bytes,
                self.storage_download_bytes,
            ),
        ] {
            *sum = sum.saturating_add(more);
        }
        bucket.storage_bytes_last = self.storage_bytes;
        bucket.sample_count += 1;
        usage.insert(key.as_str(), serde_json::to_vec(&bucket)?.as_slice())?;
        Ok(())
    }
}

/// One round: every row's sample of the `elapsed_secs` before it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageRound {
    pub hour_epoch: u64,
    pub elapsed_secs: u64,
    pub samples: Vec<UsageSample>,
}

/// Rounds not yet written. The meters are read and reset before a round is written, so one whose
/// commit fails is the only record of that usage: it stays here, and goes with the next.
///
/// Nothing is counted twice: a failed commit wrote nothing that this process can add to. (If the disk
/// failed it, redb refuses every write until the store is opened anew, which is after a restart.)
#[derive(Debug, Default)]
pub struct UnsavedUsage(Vec<UsageRound>);

impl UnsavedUsage {
    pub fn push(&mut self, round: UsageRound) {
        if !round.samples.is_empty() {
            self.0.push(round);
        }
    }

    /// Write them all, or keep them all. Returns the rows left out because their bucket
    /// or project can't be read.
    pub fn save(&mut self, store: &Store) -> Result<Vec<(String, anyhow::Error)>> {
        let unreadable = store.add_usage_rounds(&self.0)?;
        self.0.clear();
        Ok(unreadable)
    }

    pub fn rounds(&self) -> usize {
        self.0.len()
    }
}

impl Store {
    /// Add `rounds` to their rows' buckets, in one commit: each costs the disk several syncs, tens of
    /// milliseconds, and holds up every other writer meanwhile. All or nothing, but for the rows
    /// returned, whose bucket or project can't be read: a bad one costs nobody else their usage.
    ///
    /// A sample whose project was deleted meanwhile is dropped, or the id's next owner would find it
    /// on their bill. Asked in this transaction: a delete first takes the project's row and then its
    /// usage, so either this sees the row gone, or the delete sees this usage.
    fn add_usage_rounds(&self, rounds: &[UsageRound]) -> Result<Vec<(String, anyhow::Error)>> {
        let mut unreadable = Vec::new();
        if rounds.is_empty() {
            return Ok(unreadable);
        }
        let txn = self.db.begin_write()?;
        {
            let projects = txn.open_table(PROJECTS)?;
            let mut usage = txn.open_table(USAGE)?;
            for round in rounds {
                for s in &round.samples {
                    let Some(project) = projects.get(base_project_id(&s.row))? else {
                        continue;
                    };
                    let added = match serde_json::from_slice::<Project>(project.value()) {
                        Ok(p) if p.generation != s.generation => continue,
                        Ok(_) => s.add_to(&mut usage, round.hour_epoch, round.elapsed_secs),
                        Err(e) => Err(e.into()),
                    };
                    match added {
                        Err(e) if e.is::<serde_json::Error>() => {
                            unreadable.push((s.row.clone(), e))
                        }
                        // The disk's: the whole round waits for a better one.
                        added => added?,
                    }
                }
            }
        }
        self.commit(txn)?;
        Ok(unreadable)
    }

    /// Test-only: one sample, whether or not it has a project.
    #[cfg(any(test, feature = "test-support"))]
    pub fn add_sample(&self, sample: &UsageSample, hour_epoch: u64, elapsed_secs: u64) {
        let txn = self.db.begin_write().unwrap();
        let mut usage = txn.open_table(USAGE).unwrap();
        sample.add_to(&mut usage, hour_epoch, elapsed_secs).unwrap();
        drop(usage);
        txn.commit().unwrap();
    }
}
