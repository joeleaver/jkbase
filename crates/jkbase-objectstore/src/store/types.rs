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
