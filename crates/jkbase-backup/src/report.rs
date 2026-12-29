//! The keeper's report to the server: what passed its checks, what went, what is still there,
//! and what a person must hear about. One file a run, signed with the keeper's own Ed25519 key,
//! whose public half is in the server's backup config.
//!
//! **Why signed.** A verdict of "good" lets the server count a copy as confirmed and free local
//! segments, so nothing but the keeper may be able to write one. The signature covers a domain
//! tag and every byte of the body, and is checked before a byte of it is parsed.
//!
//! **What the server must do with one:**
//! - refuse a [`KeeperReport::seq`] not above the last it took: an old report replayed is
//!   validly signed;
//! - refuse a [`KeeperReport::bucket`] that isn't its nightly bucket;
//! - look every record up in its own catalogue. A verdict names only a record and version; the
//!   item, project and index sequence are the catalogue's (record.rs, "Hourly copies").
//!
//! **State, not events, wherever it can be:** [`KeeperReport::verdicts`] is every verdict on a
//! copy still listed and [`KeeperReport::listed`] every file, so a lost report costs nothing.
//! What went and `large_deletion` are this run's alone; the keeper keeps the last few reports on
//! disk for a server that was down.
//!
//! **Told before it is done.** A run that deletes first writes a whole report naming all it is
//! about to delete ([`KeeperReport::deleting`]), and after deleting a second one of the same
//! [`KeeperReport::run_unix`], which says all the first did and takes its place. If the first is
//! the last there is, that run was cut off, and the next one tells what became of it.
//!
//! On disk: `jkbase-keeper-report 1\n`, the signature in base64, `\n`, then the body as JSON.

use crate::record::MAX_VERSION_ID;
use crate::{Error, ItemId, Result, names};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use jkbase_seal::ObjectId;
use serde::{Deserialize, Serialize};
use std::path::Path;
use zeroize::Zeroizing;

const FORMAT: u32 = 1;
const MAGIC: &[u8] = b"jkbase-keeper-report 1\n";
/// What is signed is this, then the body: a signature made for anything else never passes here.
const DOMAIN: &[u8] = b"jkbase-keeper/v1/report\0";
/// Base64 of a 64-byte signature.
const SIG_LEN: usize = 88;
/// Room for some ten million files; the server refuses more before reading it into memory, where
/// it then needs about twice this ([`KeeperReport::verify`]).
pub const MAX_REPORT: u64 = 256 << 20;
/// Longest [`Verdict::why`], in bytes of printable ASCII.
pub const MAX_WHY: usize = 200;
/// Longest entry of [`Versions::others`], in bytes of printable ASCII.
pub const MAX_LINE: usize = 1500;
/// Longest subject and body of a [`Email`].
const MAX_EMAIL: usize = 16 << 10;

/// One run's report. See the module docs for what the server must check.
///
/// **A new field here, or in a struct it holds, makes older servers refuse the reports that have
/// it:** say so in that release's notes on going back (docs/keeper.md, "After going back").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeeperReport {
    pub format: u32,
    /// Always above every earlier report's, also after the keeper lost its notes.
    pub seq: u64,
    /// The nightly bucket this is about.
    pub bucket: String,
    /// When the run started. What was uploaded since isn't in `listed`.
    pub run_unix: u64,
    /// Whether this run could delete.
    pub deletion: Deletion,
    /// The last verdict on every nightly copy that has one and is still at the provider;
    /// if they are too many, those of the items known the longest, and an alert says how many
    /// were left out. A copy without one is unchecked, never bad. One found good that has since
    /// lost a file is bad from the first run that sees it, `checked_unix` being that run's time,
    /// or the second after its last check if that run's clock was in doubt.
    pub verdicts: Vec<Verdict>,
    /// Files (`o/<id>`, nightly bucket) this run deleted the last version of. Here and in the
    /// next three: or an earlier run did, which was cut off before it could say so.
    pub gone: FileIds,
    /// Copies this run deleted: their records, or control-store versions.
    pub gone_copies: Vec<CopyName>,
    /// Files this run deleted the last version of in the hourly bucket.
    #[serde(default, skip_serializing_if = "FileIds::is_empty")]
    pub gone_hourly: FileIds,
    /// All else this run deleted, as in [`Versions::others`]; and `name: an earlier version` of
    /// a file an earlier run deleted, whose name had been used again before that could be told.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gone_others: Vec<String>,
    /// What may have gone, and isn't known to have: all a run is about to delete, in the report
    /// before it starts; in the one after, only what the provider answered with an error.
    /// A later report says which of it went.
    #[serde(default, skip_serializing_if = "Versions::is_empty")]
    pub deleting: Versions,
    /// Every file (`o/<id>`, nightly bucket) still at the provider: a file that left the
    /// server's index but is in here is still locked or kept, and still counts. `None` if the
    /// listing was incomplete, or there are more than fit, which says nothing about any file.
    pub listed: Option<FileIds>,
    /// What both buckets hold as this is written, for the operator: what is in `deleting` counts
    /// still. `None` if not everything could be seen (a listing cut short, a record or part list not
    /// served): then a copy without a verdict is only unknown.
    #[serde(default)]
    pub kept: Option<Kept>,
    pub alerts: Vec<Alert>,
    /// The day's email about a large deletion, for the server to deliver as it is.
    pub large_deletion: Option<Email>,
}

/// What is stored, and paid for, in each bucket.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Kept {
    pub nightly: Held,
    pub hourly: Held,
}

/// One bucket's versions. A control-store version is a copy, and no file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Held {
    pub copies: u64,
    pub files: u64,
    /// Of both.
    pub bytes: u64,
}

/// Versions of every kind a keeper deletes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Versions {
    /// Records and control-store versions, in either bucket.
    pub copies: Vec<CopyName>,
    /// Files (`o/<id>`) in the nightly bucket, and in the hourly one.
    pub files: FileIds,
    pub hourly_files: FileIds,
    /// `name@version` of retire notes, records given up, delete markers, and files of whose name
    /// there is more than one version. Printable ASCII, at most [`MAX_LINE`]; text for a person.
    pub others: Vec<String>,
}

impl Versions {
    pub fn is_empty(&self) -> bool {
        self.copies.is_empty()
            && self.files.is_empty()
            && self.hourly_files.is_empty()
            && self.others.is_empty()
    }
}

/// Whether a run deleted what was due.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub enum Deletion {
    On,
    /// The operator's switch is off (it is until turned on).
    Off,
    /// The keeper couldn't be sure of what it saw, so deleted nothing: each reason.
    Blocked(Vec<String>),
}

/// A copy's record, exactly; for a control-store copy, [`names::CONTROL_STORE`] and its version.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CopyName {
    pub record: String,
    pub version_id: String,
}

/// What the keeper found when it last checked a copy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Verdict {
    pub copy: CopyName,
    pub good: bool,
    pub checked_unix: u64,
    /// Why it is bad, or what was looked at in a good one: printable ASCII, at most [`MAX_WHY`].
    /// It may quote a tenant's bytes, so it is text for an operator's log, never a tenant's page
    /// and never parsed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// Of a good mail copy: the newest changes may not be in it, and nothing tells how many. Left
    /// out when false, as a server from before this refuses a report that has it. False doesn't
    /// say that nothing is missing: a log cut at the end of a commit looks whole.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub newest_may_be_missing: bool,
    /// Of a good mail copy: the whole store was read, and calendars, contacts and files were listed
    /// too. Without it only mail was looked at. Left out when false, for the same reason.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub whole_store: bool,
}

/// Which backed-up thing an alert is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Subject {
    ControlStore,
    Item(ItemId),
}

/// Something a person must hear. Repeated in every report while it holds, so the server
/// should mention each once and again when it has gone on for long.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub enum Alert {
    /// No nightly copy has arrived for two days. An item that never had one is unknown here:
    /// the server's own late-copy check covers it.
    NoNewCopy { subject: Subject, last_unix: u64 },
    /// No good copy younger than ten days; `last_good_unix` is the newest good one's upload.
    NoGoodCopy {
        subject: Subject,
        last_good_unix: Option<u64>,
    },
    /// A check found the copy bad.
    BadCopy { subject: Subject, copy: CopyName },
    /// Copies arrived after the item's retire note, so the note is ignored.
    NoteIgnored { subject: Subject },
    /// Anything about the keeper itself or the buckets, already worded for a person.
    Keeper { message: String },
}

/// A plain-text email to the operator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Email {
    pub subject: String,
    pub body: String,
}

/// File ids, sorted and unique: 16 bytes each in memory, 22 characters in the report, as there
/// may be millions.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct FileIds(Vec<[u8; 16]>);

impl FileIds {
    pub fn new(ids: impl IntoIterator<Item = ObjectId>) -> Self {
        let mut v: Vec<[u8; 16]> = ids.into_iter().map(|i| *i.as_bytes()).collect();
        v.sort_unstable();
        v.dedup();
        Self(v)
    }
    pub fn contains(&self, id: &ObjectId) -> bool {
        self.0.binary_search(id.as_bytes()).is_ok()
    }
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn iter(&self) -> impl Iterator<Item = ObjectId> + '_ {
        self.0.iter().map(|b| ObjectId::from_bytes(*b))
    }
}

impl std::fmt::Debug for FileIds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "FileIds({})", self.0.len())
    }
}

impl Serialize for FileIds {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&B64.encode(self.0.as_flattened()))
    }
}

impl<'de> Deserialize<'de> for FileIds {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        d.deserialize_str(FileIdsText)
    }
}

/// Decodes the report's text in place: nearly all of a large report is this one string.
struct FileIdsText;

impl serde::de::Visitor<'_> for FileIdsText {
    type Value = FileIds;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("file ids in base64")
    }

    fn visit_str<E: serde::de::Error>(self, text: &str) -> std::result::Result<FileIds, E> {
        let room = base64::decoded_len_estimate(text.len());
        let mut ids = vec![[0u8; 16]; room.div_ceil(16)];
        let len = B64
            .decode_slice(text, ids.as_flattened_mut())
            .map_err(E::custom)?;
        ids.truncate(len / 16);
        if len % 16 != 0 || !ids.is_sorted_by(|a, b| a < b) {
            return Err(E::custom("file ids cut short, unsorted or repeated"));
        }
        Ok(FileIds(ids))
    }
}

/// `s` as a [`Verdict::why`]: whatever isn't printable ASCII becomes `?`, and it is cut.
pub fn clean_why(s: &str) -> String {
    s.chars()
        .take(MAX_WHY)
        .map(|c| match c {
            ' '..='~' => c,
            _ => '?',
        })
        .collect()
}

impl CopyName {
    /// Refuse a name no report may hold. The keeper holds every record it lists to this before
    /// it counts as a copy, so that none can make its report impossible to sign.
    pub fn validate(&self) -> Result<()> {
        let name_ok =
            self.record == names::CONTROL_STORE || names::is_plain(&self.record, names::RECORDS);
        if !name_ok || self.version_id.is_empty() || self.version_id.len() > MAX_VERSION_ID {
            return Err(bad("a copy that no record names"));
        }
        plain(&self.version_id)
            .then_some(())
            .ok_or_else(|| bad("a version id that isn't plain"))
    }
}

fn plain(s: &str) -> bool {
    s.bytes().all(|b| b.is_ascii_graphic())
}

fn bad(why: &str) -> Error {
    Error::BadReport(why.into())
}

impl KeeperReport {
    pub const FORMAT: u32 = FORMAT;

    /// Refuse what no keeper writes. Both sides run it: before signing and after verifying.
    fn validate(&self) -> Result<()> {
        if self.format != FORMAT {
            return Err(bad("unknown report format"));
        }
        for v in &self.verdicts {
            v.copy.validate()?;
            if v.why.as_ref().is_some_and(|w| clean_why(w) != *w) {
                return Err(bad("a reason that is too long or isn't plain text"));
            }
        }
        for c in self.gone_copies.iter().chain(&self.deleting.copies) {
            c.validate()?;
        }
        let line =
            |s: &String| s.len() <= MAX_LINE && s.bytes().all(|b| (b' '..=b'~').contains(&b));
        if !self
            .gone_others
            .iter()
            .chain(&self.deleting.others)
            .all(line)
        {
            return Err(bad("a name that is too long or isn't plain text"));
        }
        if let Some(e) = &self.large_deletion
            && (e.subject.contains(['\r', '\n']) || e.subject.len() + e.body.len() > MAX_EMAIL)
        {
            return Err(bad(
                "an email that is too long, or whose subject has two lines",
            ));
        }
        Ok(())
    }

    /// The report as the server reads it: signed by `key`.
    pub fn sign(&self, key: &ReportKey) -> Result<Vec<u8>> {
        self.validate()?;
        let body = serde_json::to_vec(self).map_err(|e| bad(&e.to_string()))?;
        let sig = key.0.sign(&signed(&body));
        let mut out = Vec::with_capacity(MAGIC.len() + SIG_LEN + 1 + body.len());
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(B64.encode(sig.to_bytes()).as_bytes());
        out.push(b'\n');
        out.extend_from_slice(&body);
        if out.len() as u64 > MAX_REPORT {
            return Err(bad("too large"));
        }
        Ok(out)
    }

    /// Check `bytes` were signed by `key`'s other half, then parse them. Replays are the
    /// caller's to refuse, by [`KeeperReport::seq`].
    pub fn verify(key: &ReportVerifier, bytes: &[u8]) -> Result<Self> {
        if bytes.len() as u64 > MAX_REPORT {
            return Err(bad("too large"));
        }
        let rest = bytes
            .strip_prefix(MAGIC)
            .ok_or_else(|| bad("not a keeper report, or of another version"))?;
        let (sig, body) = match rest.split_at_checked(SIG_LEN) {
            Some((sig, body)) if body.first() == Some(&b'\n') => (sig, &body[1..]),
            _ => return Err(bad("cut short")),
        };
        let sig = B64
            .decode(sig)
            .ok()
            .and_then(|s| Signature::from_slice(&s).ok())
            .ok_or_else(|| bad("malformed signature"))?;
        key.0
            .verify_strict(&signed(body), &sig)
            .map_err(|_| bad("not signed by this keeper"))?;
        let r: Self = serde_json::from_slice(body).map_err(|e| bad(&e.to_string()))?;
        r.validate()?;
        Ok(r)
    }
}

fn signed(body: &[u8]) -> Vec<u8> {
    [DOMAIN, body].concat()
}

/// The keeper's signing key (Ed25519; zeroized on drop). Its file holds one base64 line.
pub struct ReportKey(SigningKey);

impl ReportKey {
    pub fn generate() -> Self {
        let mut seed = Zeroizing::new([0u8; 32]);
        rand_core::RngCore::fill_bytes(&mut rand_core::OsRng, &mut *seed);
        Self(SigningKey::from_bytes(&seed))
    }

    pub fn verifier(&self) -> ReportVerifier {
        ReportVerifier(self.0.verifying_key())
    }

    /// Read a key file, held to the rules of every private key file
    /// ([`jkbase_seal::read_private_file`]).
    pub fn load(path: &Path) -> Result<Self> {
        let text = jkbase_seal::read_private_file(path)?;
        let wrong = || bad("the signing key file must hold one base64 line of 32 bytes");
        let bytes = Zeroizing::new(B64.decode(text.trim()).map_err(|_| wrong())?);
        let seed: Zeroizing<[u8; 32]> =
            Zeroizing::new(bytes.as_slice().try_into().map_err(|_| wrong())?);
        Ok(Self(SigningKey::from_bytes(&seed)))
    }

    /// The secret as [`ReportKey::load`] reads it, for writing the file once.
    pub fn to_secret_line(&self) -> Zeroizing<String> {
        let seed = Zeroizing::new(self.0.to_bytes());
        let mut line = Zeroizing::new(B64.encode(*seed));
        line.push('\n');
        line
    }
}

/// The public half of a [`ReportKey`]: base64 in the server's config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportVerifier(VerifyingKey);

impl std::fmt::Display for ReportVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&B64.encode(self.0.as_bytes()))
    }
}

impl std::str::FromStr for ReportVerifier {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        B64.decode(s.trim())
            .ok()
            .and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
            .and_then(|b| VerifyingKey::from_bytes(&b).ok())
            // A small-order key verifies signatures nobody made.
            .filter(|k| !k.is_weak())
            .map(Self)
            .ok_or_else(|| bad("the keeper's public signing key must be base64 of 32 bytes"))
    }
}

#[cfg(test)]
#[path = "report_tests.rs"]
mod tests;
