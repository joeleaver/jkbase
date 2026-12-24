//! Remote names. Everything is a random id under a one-letter prefix, so a bucket listing (all
//! OVH and the outside check ever see) shows no project, database or customer name, and the
//! keeper can list each kind on its own. No name is used twice, except the control store's:
//! it must be findable with nothing but the recovery key, so each of its copies is a new
//! *version* of one fixed name.

use jkbase_seal::ObjectId;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt;

/// Sealed data files (`o/<id>`).
pub const OBJECTS: &str = "o/";
/// Copy records (`r/<random>`).
pub const RECORDS: &str = "r/";
/// Retire notes (`t/<random>`).
pub const RETIRE_NOTES: &str = "t/";
/// The control-store backup: one name, a new version per copy.
pub const CONTROL_STORE: &str = "control-store";

pub fn object(id: &ObjectId) -> String {
    format!("{OBJECTS}{}", id.to_hex())
}

/// A fresh name for a record or retire note.
pub fn new_record() -> String {
    format!("{RECORDS}{}", ObjectId::random().to_hex())
}

pub fn new_retire_note() -> String {
    format!("{RETIRE_NOTES}{}", ObjectId::random().to_hex())
}

/// Longest name [`is_plain`] accepts after its prefix; ours are 32 characters.
const MAX_NAME: usize = 200;

/// Whether `name` is `prefix` and then something a request, a report and a config can all hold:
/// not empty, not long, printable ASCII, and no `.` or `..` segment, which URLs collapse. Wider
/// than the names this version gives, so that another version's still read as records.
pub fn is_plain(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix).is_some_and(|r| {
        (1..=MAX_NAME).contains(&r.len())
            && r.bytes().all(|b| b.is_ascii_graphic())
            && !r.split('/').any(|s| s == "." || s == "..")
    })
}

/// The id in an `o/<id>` name, or `None` for anything else.
pub fn parse_object(name: &str) -> Option<ObjectId> {
    ObjectId::from_hex(name.strip_prefix(OBJECTS)?).ok()
}

/// The random id of one backed-up thing (a database, a project's mail, a disk, a project's
/// files). The server maps it to what it is in the control store; remotely it is only a
/// number.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ItemId(#[serde(with = "crate::serde_hex::object_id")] ObjectId);

impl ItemId {
    pub fn random() -> Self {
        Self(ObjectId::random())
    }
    pub fn to_hex(&self) -> String {
        self.0.to_hex()
    }
    pub fn from_hex(s: &str) -> crate::Result<Self> {
        Ok(Self(ObjectId::from_hex(s)?))
    }
}

impl fmt::Debug for ItemId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ItemId({})", self.to_hex())
    }
}

impl fmt::Display for ItemId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

/// Whose an item is, so that the keeper can share its time between customers and not between
/// what they own: a hash of the tenant's id, which is itself random, so it names nobody.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct OwnerId(#[serde(with = "crate::serde_hex::object_id")] ObjectId);

impl OwnerId {
    pub fn of(tenant_id: &str) -> Self {
        let mut h = Sha256::new();
        h.update(b"jkbase backup owner\0");
        h.update(tenant_id.as_bytes());
        let mut id = [0; 16];
        id.copy_from_slice(&h.finalize()[..16]);
        Self(ObjectId::from_bytes(id))
    }
}

impl fmt::Debug for OwnerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "OwnerId({})", self.0.to_hex())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip_and_carry_nothing_else() {
        let id = ObjectId::random();
        assert_eq!(parse_object(&object(&id)), Some(id));
        assert_eq!(parse_object("o/xyz"), None);
        assert_eq!(parse_object(&format!("r/{}", id.to_hex())), None);
        assert!(new_record().starts_with(RECORDS) && new_record() != new_record());
        assert_eq!(new_retire_note().len(), 2 + 32);
    }

    #[test]
    fn plain_names_can_be_asked_for_and_reported() {
        let long = "x".repeat(MAX_NAME);
        for ok in [
            &new_record(),
            "r/a",
            "r/a/b",
            "r/a..b",
            &format!("r/{long}"),
        ] {
            assert!(is_plain(ok, RECORDS), "{ok}");
        }
        let too_long = format!("r/{long}x");
        for odd in [
            "r/", "r", "", "t/a", "r/.", "r/..", "r/a/../b", "r/a b", "r/\u{e9}", "r/a\n",
            &too_long,
        ] {
            assert!(!is_plain(odd, RECORDS), "{odd:?}");
        }
    }
}
