//! Managed mailboxes: which `Message-ID` the provider gave a letter in place of its writer's
//! (docs/managed-mailboxes-design.md §6.4), so that replies stay in their conversation both ways.
//!
//! - **A project meets its own pairs only.** They are filed under its `mail_id`, which is random and
//!   never used again, and the server finds that by the send's record or the mailbox, never by what
//!   a message says.
//! - **One id of a writer's has several of the provider's:** the mail program submits a letter once
//!   for each domain it goes to. A follow-up names the one that its recipients got.
//! - **Bounded:** [`LETTER_IDS_KEPT`] a project, the oldest go first, and none stays longer than
//!   [`LETTER_IDS_SECS`]. A pair lost is a conversation shown in two, nothing more.
//!
//! The rows are in [`MAIL_GLOBAL`], which every build has and reads by key only: a table of their own
//! would keep an older build from copying the store. For each pair there are three:
//! - `letter_id:p:{mail_id}:{provider's}`: the writer's, and when ([`Pair`]);
//! - `letter_id:w:{mail_id}:{hash of the writer's}:{time}:{provider's}`: [`marks`] of the domains it
//!   went to;
//! - `letter_id:t:{mail_id}:{time}:{provider's}`: nothing, to find the oldest.
//!
//! And for each project `letter_id:n:{mail_id}`, how many it has.

use super::mail_domains::unreadable_row;
use super::mail_sends::decode;
use super::txn::ReadTxn;
use super::*;
use jkbase_common::mail_inbound::{MailboxTarget, sha256_hex};
use jkbase_common::mail_letter_ids::{MAX_LETTER_IDS, is_letter_id, is_provider_id};
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// How long a pair is kept.
pub const LETTER_IDS_SECS: u64 = 400 * 86_400;
/// Pairs of one project.
pub const LETTER_IDS_KEPT: u64 = 20_000;
/// Pairs removed in one transaction: other writers wait for it.
pub const LETTER_IDS_SWEPT: usize = 500;
/// Of one id's pairs, those looked at for the right domain. A letter goes to 50 at most.
const LOOKED_AT: usize = 50;

const BY_PROVIDER: &str = "letter_id:p:";
const BY_WRITER: &str = "letter_id:w:";
const BY_TIME: &str = "letter_id:t:";
const COUNT: &str = "letter_id:n:";

#[derive(Serialize, Deserialize)]
struct Pair {
    /// The writer's id.
    id: String,
    at: u64,
}

/// The keys of one pair.
struct Keys {
    provider: String,
    writer: String,
    time: String,
}

impl Keys {
    fn new(mail_id: &str, provider: &str, p: &Pair) -> Self {
        let at = p.at;
        Self {
            provider: format!("{BY_PROVIDER}{mail_id}:{provider}"),
            writer: format!("{}{at:020}:{provider}", of_writer(mail_id, &p.id)),
            time: format!("{BY_TIME}{mail_id}:{at:020}:{provider}"),
        }
    }
}

fn of_writer(mail_id: &str, id: &str) -> String {
    format!("{BY_WRITER}{mail_id}:{}:", short(id, 32))
}

fn short(s: &str, n: usize) -> String {
    let mut h = sha256_hex(s.as_bytes());
    h.truncate(n);
    h
}

/// The domains of `addresses`, each as eight letters: enough to tell those of one letter apart.
fn marks<'a>(addresses: impl IntoIterator<Item = &'a String>) -> BTreeSet<String> {
    let domains = addresses.into_iter().filter_map(|a| a.rsplit_once('@'));
    domains
        .map(|(_, d)| short(&d.to_ascii_lowercase(), 8))
        .collect()
}

/// Everything that starts with `prefix`, which ends in a colon.
fn all(prefix: &str) -> (String, String) {
    let stem = prefix.strip_suffix(':').unwrap_or(prefix);
    (prefix.to_string(), format!("{stem};"))
}

/// A key of [`BY_TIME`], taken apart.
fn timed(key: &str) -> Option<(&str, u64, &str)> {
    let mut parts = key.strip_prefix(BY_TIME)?.splitn(3, ':');
    let (mail_id, at, provider) = (parts.next()?, parts.next()?, parts.next()?);
    Some((mail_id, at.parse().ok()?, provider))
}

impl Store {
    /// The provider took a letter written as `id` and calls it `provider`: in the transaction that
    /// records the send. An id that can't be paired is no error, and nothing is written.
    pub(super) fn note_letter_id_in(
        txn: &redb::WriteTransaction,
        mail_id: &str,
        id: &str,
        provider: &str,
        recipients: &BTreeSet<String>,
        now: u64,
    ) -> Result<()> {
        if !is_letter_id(id) || !is_provider_id(provider) {
            return Ok(());
        }
        let mut t = txn.open_table(MAIL_GLOBAL)?;
        let count = format!("{COUNT}{mail_id}");
        let mut n = count_of(t.get(count.as_str())?.map(|v| v.value().to_vec()));
        while n >= LETTER_IDS_KEPT {
            let (lo, hi) = all(&format!("{BY_TIME}{mail_id}:"));
            let oldest = t.range(lo.as_str()..hi.as_str())?.next().transpose()?;
            let Some(oldest) = oldest.map(|(k, _)| k.value().to_string()) else {
                n = 0;
                break;
            };
            remove(&mut t, &oldest)?;
            n -= 1;
        }
        let pair = Pair {
            id: id.to_string(),
            at: now,
        };
        let keys = Keys::new(mail_id, provider, &pair);
        t.insert(
            keys.provider.as_str(),
            serde_json::to_vec(&pair)?.as_slice(),
        )?;
        let to = serde_json::to_vec(&marks(recipients))?;
        t.insert(keys.writer.as_str(), to.as_slice())?;
        t.insert(keys.time.as_str(), &[][..])?;
        t.insert(count.as_str(), (n + 1).to_string().as_bytes())?;
        Ok(())
    }

    /// For a letter on its way out: the provider's ids of those that its writer's `ids` name.
    pub fn letter_ids_out(
        &self,
        send_id: &str,
        ids: &[String],
    ) -> Result<BTreeMap<String, String>> {
        let txn = self.db.begin_read()?;
        let Some(rec) = Self::get_send_in(&txn, send_id)? else {
            return Ok(BTreeMap::new());
        };
        let to = marks(&rec.recipients);
        let t = txn.read_table(MAIL_GLOBAL)?;
        let mut out = BTreeMap::new();
        for id in ids.iter().take(MAX_LETTER_IDS).filter(|i| is_letter_id(i)) {
            let (lo, hi) = all(&of_writer(&rec.mail_id, id));
            let mut newest = None;
            for e in t.range(lo.as_str()..hi.as_str())?.rev().take(LOOKED_AT) {
                let (k, v) = e?;
                let Some((_, provider)) = k.value().rsplit_once(':') else {
                    continue;
                };
                // One that can't be read is as good as any for another domain.
                let went_to: BTreeSet<String> = decode(v.value()).unwrap_or_default();
                if !went_to.is_disjoint(&to) {
                    newest = Some(provider.to_string());
                    break;
                }
                newest.get_or_insert_with(|| provider.to_string());
            }
            out.extend(newest.map(|p| (id.clone(), p)));
        }
        Ok(out)
    }

    /// For mail to a mailbox: the writers' ids of those letters of its project that the provider's
    /// `ids` name.
    pub fn letter_ids_in(
        &self,
        mailbox: &MailboxTarget,
        ids: &[String],
    ) -> Result<BTreeMap<String, String>> {
        let txn = self.db.begin_read()?;
        let mut out = BTreeMap::new();
        let Some(plane) = Self::plane_by_id_in(&txn, &mailbox.mbx_id)? else {
            return Ok(out);
        };
        let row = match txn
            .read_table(MAIL_OUTBOUND)?
            .get(plane.project_id.as_str())?
        {
            Some(v) => decode::<MailOutbound>(v.value())?,
            None => return Ok(out),
        };
        // Left by an earlier owner of the name.
        if row.tenant_id != plane.tenant_id {
            return Ok(out);
        }
        let t = txn.read_table(MAIL_GLOBAL)?;
        for id in ids
            .iter()
            .take(MAX_LETTER_IDS)
            .filter(|i| is_provider_id(i))
        {
            let key = format!("{BY_PROVIDER}{}:{id}", row.mail_id);
            let Some(v) = t.get(key.as_str())? else {
                continue;
            };
            match decode::<Pair>(v.value()) {
                Ok(p) => drop(out.insert(id.clone(), p.id)),
                Err(e) => unreadable_row("letter ids", &key, &e),
            }
        }
        Ok(out)
    }

    /// Remove some of the pairs that are too old, or whose project is gone, [`LETTER_IDS_SWEPT`] at
    /// most: how many there were. The caller asks again until there are none, and others get to
    /// write in between.
    pub fn gc_letter_ids(&self, now: u64) -> Result<usize> {
        let stale = self.stale_letter_ids(now.saturating_sub(LETTER_IDS_SECS))?;
        if stale.is_empty() {
            return Ok(0);
        }
        let txn = self.db.begin_write()?;
        {
            let mut t = txn.open_table(MAIL_GLOBAL)?;
            let mut gone: BTreeMap<&str, u64> = BTreeMap::new();
            for key in &stale {
                if remove(&mut t, key)?
                    && let Some((mail_id, ..)) = timed(key)
                {
                    *gone.entry(mail_id).or_default() += 1;
                }
            }
            for (mail_id, gone) in gone {
                let key = format!("{COUNT}{mail_id}");
                let n = count_of(t.get(key.as_str())?.map(|v| v.value().to_vec()));
                match n.saturating_sub(gone) {
                    0 => drop(t.remove(key.as_str())?),
                    n => drop(t.insert(key.as_str(), n.to_string().as_bytes())?),
                }
            }
        }
        txn.commit()?;
        Ok(stale.len())
    }

    /// Reads only: the keys by time of what is to go. Of a project whose oldest pair may stay, no more
    /// than that one is looked at.
    fn stale_letter_ids(&self, before: u64) -> Result<Vec<String>> {
        let txn = self.db.begin_read()?;
        // `None` if a row can't be read: any project may be that one's, so only age counts.
        let mut live = Some(HashSet::new());
        for e in txn.read_table(MAIL_OUTBOUND)?.iter()? {
            match decode::<MailOutbound>(e?.1.value()) {
                Ok(o) => drop(live.as_mut().map(|l| l.insert(o.mail_id))),
                Err(_) => {
                    live = None;
                    break;
                }
            }
        }
        let known = |mail_id: &str| live.as_ref().is_none_or(|l| l.contains(mail_id));
        let t = txn.read_table(MAIL_GLOBAL)?;
        let (mut from, end) = all(BY_TIME);
        let mut stale = Vec::new();
        'projects: loop {
            for e in t.range(from.as_str()..end.as_str())? {
                let key = e?.0.value().to_string();
                let keep = timed(&key).filter(|(mail_id, at, _)| *at >= before && known(mail_id));
                if let Some((mail_id, ..)) = keep {
                    from = all(&format!("{BY_TIME}{mail_id}:")).1;
                    continue 'projects;
                }
                stale.push(key);
                if stale.len() == LETTER_IDS_SWEPT {
                    break;
                }
            }
            return Ok(stale);
        }
    }
}

fn count_of(row: Option<Vec<u8>>) -> u64 {
    let text = row.and_then(|r| String::from_utf8(r).ok());
    text.and_then(|t| t.parse().ok()).unwrap_or(0)
}

/// The pair whose key by time is `key`; whether it was there.
fn remove(t: &mut redb::Table<&str, &[u8]>, key: &str) -> Result<bool> {
    let there = t.remove(key)?.is_some();
    if let Some((mail_id, at, provider)) = timed(key) {
        let row = format!("{BY_PROVIDER}{mail_id}:{provider}");
        let pair = match t.remove(row.as_str())? {
            Some(v) => decode::<Pair>(v.value()).ok(),
            None => None,
        };
        if let Some(pair) = pair {
            let pair = Pair { at, ..pair };
            t.remove(Keys::new(mail_id, provider, &pair).writer.as_str())?;
        }
    }
    Ok(there)
}
