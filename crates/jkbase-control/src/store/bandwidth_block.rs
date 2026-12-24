//! The monthly bandwidth cap's block: written here, from a project's usage and its cap, and read by
//! everything that would start one of its VMs.

use super::*;

impl Store {
    /// Why nothing of `project_id` may start now, as its owner reads it; `None` when it may. An
    /// earlier month's block refuses nothing, before the metering tick that clears it too. An `Err`
    /// is unknown, never "not blocked".
    pub fn bandwidth_block(&self, project_id: &str, now: u64) -> Result<Option<String>> {
        let status = self.get_quota_status(project_id)?;
        if !status.is_some_and(|s| s.bandwidth_blocked && s.blocked_month == month_start_epoch(now))
        {
            return Ok(None);
        }
        let ends = chrono::DateTime::from_timestamp(next_month_start_epoch(now) as i64, 0)
            .context("next month is out of range")?
            .format("%-d %B %Y, %H:%M UTC");
        Ok(Some(format!(
            "this project is over its monthly bandwidth limit, so it can't be deployed or started \
             until {ends}, or until its limit is raised"
        )))
    }

    /// Bring `project_id`'s block in line with its usage this month; whether it is blocked now.
    ///
    /// The cap is read in the transaction that writes the block: of a raise and a metering tick at
    /// the same moment, whichever comes last sees the raised cap. Usage read before it only grows,
    /// so at worst the next tick blocks.
    pub fn update_bandwidth_block(&self, project_id: &str, now: u64) -> Result<bool> {
        let month_start = month_start_epoch(now);
        let used = self
            .project_month_to_date(project_id, month_start)?
            .bandwidth_bytes();
        self.settle_bandwidth_block(project_id, used, now)
    }

    /// [`Self::update_bandwidth_block`], once `used` is known.
    pub(super) fn settle_bandwidth_block(
        &self,
        project_id: &str,
        used: u64,
        now: u64,
    ) -> Result<bool> {
        let month_start = month_start_epoch(now);
        let txn = self.db.begin_write()?;
        let cap = match txn.open_table(QUOTAS)?.get(project_id)? {
            Some(v) => serde_json::from_slice::<QuotaLimits>(v.value())?,
            None => DEFAULT_QUOTA,
        }
        .bandwidth_bytes_per_month;
        let over = used > cap;
        {
            let mut table = txn.open_table(QUOTA_STATUS)?;
            let status = match table.get(project_id)? {
                Some(v) => Some(serde_json::from_slice::<QuotaStatus>(v.value())?),
                None => None,
            };
            let blocked_month = status
                .filter(|s| s.bandwidth_blocked)
                .map(|s| s.blocked_month);
            let unchanged = if over {
                blocked_month == Some(month_start)
            } else {
                blocked_month.is_none()
            };
            if unchanged {
                return Ok(over);
            }
            let status = QuotaStatus {
                project_id: project_id.to_string(),
                bandwidth_blocked: over,
                blocked_reason: over.then(|| "monthly bandwidth cap exceeded".to_string()),
                blocked_at: if over { now } else { 0 },
                blocked_month: month_start,
            };
            table.insert(project_id, serde_json::to_vec(&status)?.as_slice())?;
        }
        txn.commit()?;
        if over {
            tracing::warn!(project = %project_id, used, cap, "bandwidth cap exceeded; blocking wake");
        } else {
            tracing::info!(project = %project_id, "bandwidth block cleared");
        }
        Ok(over)
    }
}
