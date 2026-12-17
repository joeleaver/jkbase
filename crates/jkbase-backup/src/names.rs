//! Remote names. Everything is a random id under a one-letter prefix, so a bucket listing (all
//! OVH and the outside check ever see) shows no project, database or customer name, and the
//! keeper can list each kind on its own. No name is used twice, except the control store's:
//! it must be findable with nothing but the recovery key, so each of its copies is a new
//! *version* of one fixed name.

use jkbase_seal::ObjectId;
use serde::{Deserialize, Serialize};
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
}
