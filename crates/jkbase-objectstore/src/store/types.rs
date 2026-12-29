use super::ids::hex;
use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};

/// Per-upload info persisted at multipart-initiate (the final object's key +
/// content-type, applied at complete).
#[derive(Serialize, Deserialize)]
pub(crate) struct UploadInfo {
    pub key: String,
    pub content_type: String,
    /// Unix seconds at which the upload was initiated. Defaulted to 0 for
    /// uploads created before this field existed (pre-hardening).
    #[serde(default)]
    pub initiated: u64,
    /// `Cache-Control` captured at initiate, applied to the completed object.
    #[serde(default)]
    pub cache_control: Option<String>,
    /// Captured at initiate, applied to the completed object.
    #[serde(default, skip_serializing_if = "StorageClass::is_standard")]
    pub storage_class: StorageClass,
}

/// Metadata for a stored object (mirrors the S3 fields the API exposes).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ObjectMeta {
    pub key: String,
    pub size: u64,
    /// S3 etag (the API layer quotes it): hex MD5 of the bytes for a single PUT,
    /// `md5(part md5s)-<count>` for a multipart upload.
    pub etag: String,
    pub content_type: String,
    /// Last-modified, unix seconds.
    pub last_modified: u64,
    /// Client-supplied `Cache-Control` to echo on GET/HEAD. `#[serde(default)]` so
    /// rows written before this field existed still deserialize (as `None`).
    #[serde(default)]
    pub cache_control: Option<String>,
    /// Which tier the bytes belong in. Omitted from the row when standard, so rows
    /// written before the field existed and standard rows written now are the same bytes.
    #[serde(default, skip_serializing_if = "StorageClass::is_standard")]
    pub storage_class: StorageClass,
    /// SHA-256 of the whole content, lowercase hex: always worked out here, never a client's word.
    /// `None` in rows from before the field, and in a multipart object until its bytes were read
    /// back ([`ObjectStore::object_sha256`](super::ObjectStore::object_sha256)). A server from
    /// before the field drops it from the rows it rewrites, so it never outlives its content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

impl ObjectMeta {
    /// Whether both are the same write of the key. The SHA-256 is left out: it may be recorded
    /// after the write, and a sent version doesn't become another for it.
    pub(crate) fn same_version(&self, other: &Self) -> bool {
        // Every field is named: a new one is compared too, or left out here on purpose.
        let Self {
            key,
            size,
            etag,
            content_type,
            last_modified,
            cache_control,
            storage_class,
            sha256: _,
        } = self;
        *key == other.key
            && *size == other.size
            && *etag == other.etag
            && *content_type == other.content_type
            && *last_modified == other.last_modified
            && *cache_control == other.cache_control
            && *storage_class == other.storage_class
    }

    /// Whether segments of these MD5s, in order, are the bytes the object was stored with, as its
    /// etag tells; `None` where it can't: a multipart object migrated from layout 1 is one
    /// segment, whatever its parts were. Nor can an etag that is no MD5 at all.
    pub fn holds(&self, md5s: &[[u8; 16]]) -> Option<bool> {
        let digest = self.etag.split('-').next()?;
        if digest.len() != 32 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let of = match self.etag.split_once('-') {
            None => md5s.first().filter(|_| md5s.len() == 1).map(|m| hex(m))?,
            Some((_, n)) if n.parse() == Ok(md5s.len()) => {
                format!("{}-{n}", hex(&Md5::digest(md5s.concat())))
            }
            Some(_) => return None,
        };
        Some(self.etag == of)
    }
}

/// An object's storage class, by its S3 name. `StandardIa` is jkbase's slow tier: bytes
/// land on local disk and a background mover takes them to the remote copies.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum StorageClass {
    #[default]
    Standard,
    StandardIa,
}

impl StorageClass {
    /// The S3 name (`x-amz-storage-class`, `<StorageClass>`).
    pub fn as_s3(self) -> &'static str {
        match self {
            StorageClass::Standard => "STANDARD",
            StorageClass::StandardIa => "STANDARD_IA",
        }
    }

    /// Parse an S3 name. Only the classes jkbase offers: any other (GLACIER,
    /// ONEZONE_IA, …) is refused rather than silently stored as something else.
    pub fn from_s3(s: &str) -> Option<Self> {
        match s {
            "STANDARD" => Some(StorageClass::Standard),
            "STANDARD_IA" => Some(StorageClass::StandardIa),
            _ => None,
        }
    }

    pub fn is_standard(&self) -> bool {
        *self == StorageClass::Standard
    }
}

/// Everything about a single PUT but its body, for [`ObjectStore::put_object_with`](super::ObjectStore::put_object_with).
#[derive(Debug, Clone)]
pub struct PutOptions {
    pub content_type: String,
    pub cache_control: Option<String>,
    /// SHA-256 (hex) the body must hash to; `None` for unsigned or streaming payloads.
    pub expected_sha256: Option<String>,
    /// The declared Content-Length, which sizes the upload deadline.
    pub declared_len: Option<u64>,
    /// Set by the S3 header, or forced by the embedding server (a project's slow
    /// prefixes).
    pub storage_class: StorageClass,
    /// Only if nothing has the name when the write commits (S3's `If-None-Match: *`); else
    /// [`ObjectError::AlreadyExists`](super::ObjectError::AlreadyExists), and nothing changed.
    pub create_only: bool,
}

/// The conditions a multipart completion is held to, checked in its commit.
#[derive(Debug, Clone, Copy, Default)]
pub struct CompleteOptions {
    /// Refuse ([`ObjectError::SlowAllowanceExceeded`](super::ObjectError::SlowAllowanceExceeded))
    /// a slow-class upload whose object would be larger than this: what the embedding server
    /// charged the request against its slow budget. `None`: no limit (the engine on its own).
    pub slow_allowance: Option<u64>,
    /// As [`PutOptions::create_only`]. A refused upload stays, as in S3, until aborted or swept.
    pub create_only: bool,
}

impl Default for PutOptions {
    fn default() -> Self {
        Self {
            content_type: "application/octet-stream".into(),
            cache_control: None,
            expected_sha256: None,
            declared_len: None,
            storage_class: StorageClass::Standard,
            create_only: false,
        }
    }
}

/// Result page from `list_objects`. Holds the current page plus pagination
/// state for the next call.
#[derive(Debug)]
pub struct ListPage {
    pub objects: Vec<ObjectMeta>,
    pub is_truncated: bool,
    /// When `is_truncated`, the last key returned; pass as `start_after` next call.
    pub next_continuation_token: Option<String>,
}

/// Result page from `list_v2` — like [`ListPage`] but with S3 `delimiter` support.
/// Keys whose remainder after `prefix` contains the delimiter are folded into a
/// single `common_prefixes` entry (the "folder" at this level) instead of being
/// listed individually; only keys with no further delimiter appear in `objects`.
#[derive(Debug)]
pub struct ListV2Page {
    pub objects: Vec<ObjectMeta>,
    /// Distinct `prefix + …segment… + delimiter` strings folded out of `objects`,
    /// sorted; empty when `delimiter` is `None`.
    pub common_prefixes: Vec<String>,
    pub is_truncated: bool,
    /// When `is_truncated`, the last entry's sort key — an object key OR a common
    /// prefix. Pass as `start_after`/continuation-token on the next call.
    pub next_continuation_token: Option<String>,
}

/// A pending multipart upload (returned by `list_multipart_uploads`).
#[derive(Debug)]
pub struct MultipartUpload {
    pub upload_id: String,
    pub key: String,
    /// Unix seconds at which the upload was initiated (0 for pre-hardening uploads).
    pub initiated: u64,
}
