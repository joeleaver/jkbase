//! Usage metering: hourly rollups and month-to-date sums.

use super::*;
use jkbase_common::vm_role::{VmRole, vm_id};

/// One hour's metered usage for a project. Counters accumulate across samples
/// within the hour; storage is a gauge so we keep both its time-integral
/// (`storage_byte_seconds`, for GB-hour billing) and the latest reading.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsageBucket {
    pub project_id: String,
    /// Epoch seconds floored to the hour: `(now / 3600) * 3600`.
    pub hour_epoch: u64,
    /// CPU jiffies (USER_HZ=100); convert to seconds (/100.0) only at display.
    pub cpu_jiffies: u64,
    /// TAP rx bytes = guest egress.
    pub rx_bytes: u64,
    /// TAP tx bytes = guest ingress.
    pub tx_bytes: u64,
    /// Time-integral of the storage gauge (bytes * seconds) for the hour.
    pub storage_byte_seconds: u64,
    /// Latest sampled storage gauge (bytes).
    pub storage_bytes_last: u64,
    pub sample_count: u32,
    /// Build-VM WALL seconds billed this hour, metered on build exit (not the 60 s
    /// sampler tick). Distinct from `cpu_jiffies` (runtime-VM CPU) — and deliberately
    /// not the build VM's CPU time either, so a build that uses the 4 vCPUs it was
    /// given costs the same as one that leaves them idle. One VM per build target, so
    /// a fan-out build sums its targets.
    #[serde(default)]
    pub build_seconds: u64,
    /// Seconds this hour the runtime VM was held warm by a managed-DB reach-plane
    /// relay (`Running` while `conn_count > 0`) — DB-attributable warm-time, so an
    /// idle external DB connection that pins a VM warm is billed, not free.
    /// `#[serde(default)]` for back-compat with pre-warm-metering buckets.
    #[serde(default)]
    pub warm_seconds: u64,
    /// Managed mail: recipients the provider accepted for this project this hour (metered at
    /// `submitted`, so a send that never left isn't billed).
    #[serde(default)]
    pub mail_sent: u64,
    /// Managed mail: bytes handed to the provider (message size × recipients, which is what the
    /// provider carries). Counted into the bandwidth cap with the TAP bytes.
    #[serde(default)]
    pub mail_bytes: u64,
    /// Managed mail: inbound recipients accepted for this project this hour (metered when the
    /// edge reports the message spooled).
    #[serde(default)]
    pub mail_received: u64,
    /// Inbound bytes (message size × recipients). Not added to the bandwidth cap: delivery into
    /// the VM crosses its TAP, which the TAP meter already counts.
    #[serde(default)]
    pub mail_received_bytes: u64,
    /// Slow storage tier: bytes fetched from the provider this hour (not bytes sent to the
    /// client: many tiny ranged reads must cost the tenant what they cost us). Capped monthly by
    /// `slow_read_bytes_per_month`.
    #[serde(default)]
    pub slow_read_bytes: u64,
}

/// What one row used in one tick of the meter.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageSample {
    /// The project's id, or that of a VM with a row of its own.
    pub row: String,
    pub cpu_jiffies: u64,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    /// The gauge now, not a delta.
    pub storage_bytes: u64,
    pub warm_seconds: u64,
}

impl UsageSample {
    pub fn is_zero(&self) -> bool {
        let Self {
            row: _,
            cpu_jiffies,
            rx_bytes,
            tx_bytes,
            storage_bytes,
            warm_seconds,
        } = self;
        [cpu_jiffies, rx_bytes, tx_bytes, storage_bytes, warm_seconds]
            .into_iter()
            .all(|n| *n == 0)
    }
}

/// Summed month-to-date usage. Storage is the latest gauge, not summed.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct MonthToDate {
    pub cpu_jiffies: u64,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub storage_bytes: u64,
    pub build_seconds: u64,
    #[serde(default)]
    pub warm_seconds: u64,
    #[serde(default)]
    pub mail_sent: u64,
    #[serde(default)]
    pub mail_bytes: u64,
    #[serde(default)]
    pub mail_received: u64,
    #[serde(default)]
    pub mail_received_bytes: u64,
    #[serde(default)]
    pub slow_read_bytes: u64,
}

impl MonthToDate {
    /// Bytes counted against the monthly bandwidth cap, and shown as the project's bandwidth: what
    /// crossed the TAPs both ways, plus mail handed to the provider (mail design §4(i): mail is
    /// bandwidth, not a separate billing line), so a project can't move bytes past its cap by
    /// mailing them out. Mail is metered at `submitted` by the store.
    pub fn bandwidth_bytes(&self) -> u64 {
        self.rx_bytes
            .saturating_add(self.tx_bytes)
            .saturating_add(self.mail_bytes)
    }

    /// Add another VM's counters. `storage_bytes` stays: every disk of a project is billed on the
    /// project's own row ([`jkbase_common::storage`]), and another row's gauge may be a stale one.
    fn add_vm(&mut self, vm: &MonthToDate) {
        let MonthToDate {
            cpu_jiffies,
            rx_bytes,
            tx_bytes,
            storage_bytes: _,
            build_seconds,
            warm_seconds,
            mail_sent,
            mail_bytes,
            mail_received,
            mail_received_bytes,
            slow_read_bytes,
        } = vm;
        for (sum, more) in [
            (&mut self.cpu_jiffies, cpu_jiffies),
            (&mut self.rx_bytes, rx_bytes),
            (&mut self.tx_bytes, tx_bytes),
            (&mut self.build_seconds, build_seconds),
            (&mut self.warm_seconds, warm_seconds),
            (&mut self.mail_sent, mail_sent),
            (&mut self.mail_bytes, mail_bytes),
            (&mut self.mail_received, mail_received),
            (&mut self.mail_received_bytes, mail_received_bytes),
            (&mut self.slow_read_bytes, slow_read_bytes),
        ] {
            *sum = sum.saturating_add(*more);
        }
    }
}

/// Epoch seconds of the start (00:00:00) of the UTC calendar month containing
/// `now`. The single month-boundary convention used by metering, enforcement,
/// and the usage API — all UTC, so rollover is deterministic and host-TZ-free.
pub fn month_start_epoch(now: u64) -> u64 {
    use chrono::{Datelike, TimeZone, Utc};
    let dt = match Utc.timestamp_opt(now as i64, 0).single() {
        Some(dt) => dt,
        None => return 0,
    };
    Utc.with_ymd_and_hms(dt.year(), dt.month(), 1, 0, 0, 0)
        .single()
        .map(|d| d.timestamp() as u64)
        .unwrap_or(0)
}

/// [`month_start_epoch`] of the month after the one containing `now`.
pub fn next_month_start_epoch(now: u64) -> u64 {
    // Any day 32 days after a 1st lies in the next month.
    month_start_epoch(month_start_epoch(now) + 32 * 86_400)
}

/// `[start, end)` of the UTC calendar month containing `now`.
pub fn month_bounds(now: u64) -> (u64, u64) {
    (month_start_epoch(now), next_month_start_epoch(now))
}

impl Store {
    // -- Usage (metering rollups) --

    fn usage_key(project_id: &str, hour_epoch: u64) -> String {
        format!("{project_id}:{hour_epoch:020}")
    }

    /// Add one tick's `samples`, the `elapsed_secs` before it, to their rows' buckets for the hour.
    ///
    /// All in one commit: each costs the disk several syncs, tens of milliseconds, and holds up
    /// every other writer meanwhile. A row whose bucket can't be read is left as it is and returned,
    /// so that one bad row costs nobody else's usage.
    pub fn add_usage_samples(
        &self,
        hour_epoch: u64,
        elapsed_secs: u64,
        samples: &[UsageSample],
    ) -> Result<Vec<(String, anyhow::Error)>> {
        let mut unreadable = Vec::new();
        if samples.is_empty() {
            return Ok(unreadable);
        }
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(USAGE)?;
            for s in samples {
                let key = Self::usage_key(&s.row, hour_epoch);
                let existing = table.get(key.as_str())?.map(|d| d.value().to_vec());
                let mut bucket: UsageBucket = match existing.map(|b| serde_json::from_slice(&b)) {
                    Some(Ok(bucket)) => bucket,
                    Some(Err(e)) => {
                        unreadable.push((s.row.clone(), e.into()));
                        continue;
                    }
                    None => UsageBucket {
                        project_id: s.row.clone(),
                        hour_epoch,
                        ..Default::default()
                    },
                };
                bucket.cpu_jiffies = bucket.cpu_jiffies.saturating_add(s.cpu_jiffies);
                bucket.rx_bytes = bucket.rx_bytes.saturating_add(s.rx_bytes);
                bucket.tx_bytes = bucket.tx_bytes.saturating_add(s.tx_bytes);
                bucket.storage_byte_seconds = bucket
                    .storage_byte_seconds
                    .saturating_add(s.storage_bytes.saturating_mul(elapsed_secs));
                bucket.storage_bytes_last = s.storage_bytes;
                bucket.warm_seconds = bucket.warm_seconds.saturating_add(s.warm_seconds);
                bucket.sample_count += 1;
                let out = serde_json::to_vec(&bucket)?;
                table.insert(key.as_str(), out.as_slice())?;
            }
        }
        txn.commit()?;
        Ok(unreadable)
    }

    /// One row's sample, without warm time ([`Self::add_usage_samples`]).
    #[allow(clippy::too_many_arguments)]
    pub fn add_usage(
        &self,
        project_id: &str,
        hour_epoch: u64,
        cpu_jiffies: u64,
        rx_bytes: u64,
        tx_bytes: u64,
        storage_bytes_sample: u64,
        elapsed_secs: u64,
    ) -> Result<()> {
        let sample = UsageSample {
            row: project_id.to_string(),
            cpu_jiffies,
            rx_bytes,
            tx_bytes,
            storage_bytes: storage_bytes_sample,
            warm_seconds: 0,
        };
        match self
            .add_usage_samples(hour_epoch, elapsed_secs, &[sample])?
            .pop()
        {
            Some((_, e)) => Err(e),
            None => Ok(()),
        }
    }

    /// Add `build_seconds` (build-VM WALL seconds) to a project's hourly bucket.
    /// Metered on build-VM exit (we own the lifecycle), so a build killed between
    /// 60 s sampler ticks is still billed — closing the free-compute window
    /// (threat-model P1-4).
    pub fn add_build_usage(
        &self,
        project_id: &str,
        hour_epoch: u64,
        build_seconds: u64,
    ) -> Result<()> {
        let key = Self::usage_key(project_id, hour_epoch);
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(USAGE)?;
            let existing = table.get(key.as_str())?.map(|d| d.value().to_vec());
            let mut bucket: UsageBucket = match existing {
                Some(bytes) => serde_json::from_slice(&bytes)?,
                None => UsageBucket {
                    project_id: project_id.to_string(),
                    hour_epoch,
                    ..Default::default()
                },
            };
            bucket.build_seconds = bucket.build_seconds.saturating_add(build_seconds);
            let out = serde_json::to_vec(&bucket)?;
            table.insert(key.as_str(), out.as_slice())?;
        }
        txn.commit()?;
        Ok(())
    }

    /// Add managed-mail usage to a project's hourly bucket, inside the caller's transaction (the
    /// `submitted` report meters in the same commit that marks the send submitted, so a retried
    /// report can't bill twice).
    pub(super) fn add_mail_usage_in(
        txn: &redb::WriteTransaction,
        project_id: &str,
        hour_epoch: u64,
        sent: u64,
        bytes: u64,
    ) -> Result<()> {
        let key = Self::usage_key(project_id, hour_epoch);
        let mut table = txn.open_table(USAGE)?;
        let existing = table.get(key.as_str())?.map(|d| d.value().to_vec());
        let mut bucket: UsageBucket = match existing {
            Some(bytes) => serde_json::from_slice(&bytes)?,
            None => UsageBucket {
                project_id: project_id.to_string(),
                hour_epoch,
                ..Default::default()
            },
        };
        bucket.mail_sent = bucket.mail_sent.saturating_add(sent);
        bucket.mail_bytes = bucket.mail_bytes.saturating_add(bytes);
        table.insert(key.as_str(), serde_json::to_vec(&bucket)?.as_slice())?;
        Ok(())
    }

    /// Add inbound managed-mail usage, inside the caller's transaction (the `accepted` report
    /// meters in the commit that writes its ledger rows, so a retried report can't bill twice).
    pub(super) fn add_mail_received_usage_in(
        txn: &redb::WriteTransaction,
        project_id: &str,
        hour_epoch: u64,
        received: u64,
        bytes: u64,
    ) -> Result<()> {
        let key = Self::usage_key(project_id, hour_epoch);
        let mut table = txn.open_table(USAGE)?;
        let existing = table.get(key.as_str())?.map(|d| d.value().to_vec());
        let mut bucket: UsageBucket = match existing {
            Some(bytes) => serde_json::from_slice(&bytes)?,
            None => UsageBucket {
                project_id: project_id.to_string(),
                hour_epoch,
                ..Default::default()
            },
        };
        bucket.mail_received = bucket.mail_received.saturating_add(received);
        bucket.mail_received_bytes = bucket.mail_received_bytes.saturating_add(bytes);
        table.insert(key.as_str(), serde_json::to_vec(&bucket)?.as_slice())?;
        Ok(())
    }

    /// Add slow-tier read bytes (fetched from the provider) to the project's bucket for the hour
    /// containing `now`.
    pub fn add_slow_read_usage(&self, project_id: &str, now: u64, bytes: u64) -> Result<()> {
        let hour_epoch = (now / 3600) * 3600;
        let key = Self::usage_key(project_id, hour_epoch);
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(USAGE)?;
            let existing = table.get(key.as_str())?.map(|d| d.value().to_vec());
            let mut bucket: UsageBucket = match existing {
                Some(bytes) => serde_json::from_slice(&bytes)?,
                None => UsageBucket {
                    project_id: project_id.to_string(),
                    hour_epoch,
                    ..Default::default()
                },
            };
            bucket.slow_read_bytes = bucket.slow_read_bytes.saturating_add(bytes);
            table.insert(key.as_str(), serde_json::to_vec(&bucket)?.as_slice())?;
        }
        txn.commit()?;
        Ok(())
    }

    /// All buckets for a project with `hour_epoch` in `[from_hour, to_hour]`, oldest first.
    pub fn list_usage_for_project(
        &self,
        project_id: &str,
        from_hour: u64,
        to_hour: u64,
    ) -> Result<Vec<UsageBucket>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(USAGE)?;
        let prefix = format!("{project_id}:");
        let mut out = Vec::new();
        for entry in table.iter()? {
            let (k, v) = entry?;
            if k.value().starts_with(&prefix) {
                let b: UsageBucket = serde_json::from_slice(v.value())?;
                if b.hour_epoch >= from_hour && b.hour_epoch <= to_hour {
                    out.push(b);
                }
            }
        }
        out.sort_by_key(|b| b.hour_epoch);
        Ok(out)
    }

    /// [`Self::sum_month_to_date`] over every VM of the project: what its caps are held against and
    /// its usage page shows. The rows can't be another project's: no project id has a `.`.
    pub fn project_month_to_date(
        &self,
        project_id: &str,
        month_start_epoch: u64,
    ) -> Result<MonthToDate> {
        let mut sum = self.sum_month_to_date(project_id, month_start_epoch)?;
        for role in VmRole::ALL.iter().filter(|r| r.has_own_usage_row()) {
            let row = vm_id(project_id, *role);
            sum.add_vm(&self.sum_month_to_date(&row, month_start_epoch)?);
        }
        Ok(sum)
    }

    /// Sum of all buckets of ONE usage row at/after `month_start_epoch`: the project's own, or that
    /// of another VM of it. Storage is the latest gauge (newest bucket), not summed.
    pub fn sum_month_to_date(
        &self,
        project_id: &str,
        month_start_epoch: u64,
    ) -> Result<MonthToDate> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(USAGE)?;
        // `;` follows `:`, so this is every key that starts with "{project_id}:".
        let (from, to) = (format!("{project_id}:"), format!("{project_id};"));
        let mut mtd = MonthToDate::default();
        let mut newest_hour = 0u64;
        for entry in table.range(from.as_str()..to.as_str())? {
            let (_, v) = entry?;
            let b: UsageBucket = serde_json::from_slice(v.value())?;
            if b.hour_epoch >= month_start_epoch {
                mtd.cpu_jiffies = mtd.cpu_jiffies.saturating_add(b.cpu_jiffies);
                mtd.rx_bytes = mtd.rx_bytes.saturating_add(b.rx_bytes);
                mtd.tx_bytes = mtd.tx_bytes.saturating_add(b.tx_bytes);
                mtd.build_seconds = mtd.build_seconds.saturating_add(b.build_seconds);
                mtd.warm_seconds = mtd.warm_seconds.saturating_add(b.warm_seconds);
                mtd.mail_sent = mtd.mail_sent.saturating_add(b.mail_sent);
                mtd.mail_bytes = mtd.mail_bytes.saturating_add(b.mail_bytes);
                mtd.mail_received = mtd.mail_received.saturating_add(b.mail_received);
                mtd.mail_received_bytes =
                    mtd.mail_received_bytes.saturating_add(b.mail_received_bytes);
                mtd.slow_read_bytes = mtd.slow_read_bytes.saturating_add(b.slow_read_bytes);
            }
            if b.hour_epoch >= newest_hour {
                newest_hour = b.hour_epoch;
                mtd.storage_bytes = b.storage_bytes_last;
            }
        }
        Ok(mtd)
    }

    /// Remove buckets whose `hour_epoch` is strictly older than `cutoff_hour`.
    pub fn prune_usage(&self, cutoff_hour: u64) -> Result<usize> {
        let stale: Vec<String> = {
            let txn = self.db.begin_read()?;
            let table = txn.open_table(USAGE)?;
            let mut keys = Vec::new();
            for entry in table.iter()? {
                let (k, v) = entry?;
                let b: UsageBucket = serde_json::from_slice(v.value())?;
                if b.hour_epoch < cutoff_hour {
                    keys.push(k.value().to_string());
                }
            }
            keys
        };
        if stale.is_empty() {
            return Ok(0);
        }
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(USAGE)?;
            for k in &stale {
                table.remove(k.as_str())?;
            }
        }
        txn.commit()?;
        Ok(stale.len())
    }

    /// Drop all usage buckets for a project (called on project delete).
    pub fn purge_usage(&self, project_id: &str) -> Result<usize> {
        let prefix = format!("{project_id}:");
        let keys: Vec<String> = {
            let txn = self.db.begin_read()?;
            let table = txn.open_table(USAGE)?;
            let mut keys = Vec::new();
            for entry in table.iter()? {
                let (k, _) = entry?;
                if k.value().starts_with(&prefix) {
                    keys.push(k.value().to_string());
                }
            }
            keys
        };
        if keys.is_empty() {
            return Ok(0);
        }
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(USAGE)?;
            for k in &keys {
                table.remove(k.as_str())?;
            }
        }
        txn.commit()?;
        Ok(keys.len())
    }
}
