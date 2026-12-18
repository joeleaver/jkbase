//! Row-key encodings and the small codecs every table uses.

use super::*;

pub(super) fn obj_key(bucket: &str, key: &str) -> Vec<u8> {
    [bucket.as_bytes(), &[0], key.as_bytes()].concat()
}

pub(super) fn upload_key(bucket: &str, upload_id: &str) -> Vec<u8> {
    [bucket.as_bytes(), &[0], upload_id.as_bytes()].concat()
}

pub(super) fn part_key(upload_id: &str, part: u32) -> Vec<u8> {
    [upload_id.as_bytes(), &[0], &part.to_be_bytes()].concat()
}

/// Every `bucket \0 …` key: `[bucket \0, bucket \1)`.
pub(super) fn bucket_range(bucket: &str) -> (Vec<u8>, Vec<u8>) {
    (
        [bucket.as_bytes(), &[0]].concat(),
        [bucket.as_bytes(), &[1]].concat(),
    )
}

pub(super) fn upload_part_range(upload_id: &str) -> (Vec<u8>, Vec<u8>) {
    (
        [upload_id.as_bytes(), &[0]].concat(),
        [upload_id.as_bytes(), &[1]].concat(),
    )
}

pub(super) fn json<T: Serialize + ?Sized>(v: &T) -> Vec<u8> {
    serde_json::to_vec(v).expect("index rows always serialize")
}

pub(super) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(super) fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .filter_map(|i| u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok())
        .collect()
}
