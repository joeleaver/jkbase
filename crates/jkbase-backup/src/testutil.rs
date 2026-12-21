//! Test helpers shared by the crate's unit tests: real sealed files and the entries naming them.

use crate::record::{FileRef, FileRole};
use crate::transfer::{Sealed, hex, seal_reader};
use jkbase_seal::{DataKey, Encoding, ObjectId, ObjectKey};
use std::path::Path;

pub(crate) fn file_ref(
    id: ObjectId,
    key: ObjectKey,
    enc: Encoding,
    sealed: &Sealed,
    role: FileRole,
) -> FileRef {
    let info = &sealed.info;
    FileRef {
        id,
        version_id: "v1".into(),
        role,
        sealed_size: info.sealed_len,
        sealed_sha256: hex(&info.sealed_sha256),
        inner_size: info.plain_len,
        encoding: enc,
        data_size: sealed.data_len,
        data_sha256: hex(&sealed.data_sha256),
        key,
    }
}

/// Seal `data` in `dir`; returns the sealed temp file and a `Main` entry naming it.
pub(crate) fn sealed(dir: &Path, data: &[u8], enc: Encoding) -> (tempfile::NamedTempFile, FileRef) {
    let id = ObjectId::random();
    let key = DataKey::generate().object_key(&id);
    let (tmp, info) = seal_reader(&key, &id, enc, data, dir).unwrap();
    (tmp, file_ref(id, key, enc, &info, FileRole::Main))
}

/// An entry with the given role, as a part list or record would name it.
pub(crate) fn entry(dir: &Path, data: &[u8], role: FileRole) -> FileRef {
    let (_tmp, mut f) = sealed(dir, data, Encoding::None);
    f.role = role;
    f
}
