//! `jkbase-objectstore` — the **tenant-facing** S3-compatible object store. This
//! is a tenant PRODUCT and must NEVER back the control plane (see the no-S3-for-
//! control-plane rule); it is entirely separate from `jkbase-substrate`.
//!
//! This module is the storage core: buckets + objects on the local filesystem,
//! streamed (never buffered) with S3-style MD5 etags and per-bucket isolation. The
//! HTTP API surface (PUT/GET/DELETE, multipart, presigned URLs) and tenant auth
//! are layered on top in their own cards.
//!
//! The S3 keyspace is flat (a key like `a/b` and `a/b/c` may both be objects),
//! which a hierarchical filesystem can't represent directly, so each key maps to a
//! single flat filename: `hex(key)` up to 125 bytes, a base64 of the key up to 186, and
//! beyond that (to the 1024-byte S3 limit, which no whole-key name fits) a SHA-256 of
//! the key plus its base64-encoded first 153 bytes. The original key + metadata live in
//! a sidecar. A name never contains `/` or starts with `.`, so traversal (`..`,
//! absolute paths) is structurally impossible.

pub mod aws_chunked;
pub mod cors;
mod http;
/// SigV4 lives in the `jkbase-sigv4` leaf crate (re-exported via `jkbase-common`) so the
/// object-store verify path, the agent's own-bucket sign path, AND the tenant-facing
/// `jkbase-objectstore-client` all share byte-identical canonicalization (no divergence).
/// Re-exported here so the existing `crate::sigv4::` / `jkbase_objectstore::sigv4` call
/// sites are unchanged. The tenant client itself lives in its own crate, depending only on
/// `jkbase-sigv4` + reqwest — never this engine crate.
pub use jkbase_common::sigv4;
/// What the off-host backup's reads of this store wait for; nothing else here does.
pub use jkbase_pace::ReadLimit;
mod index;
mod legacy;
pub mod segments;
mod store;
pub use cors::{CorsConfig, cors_config_to_xml, parse_cors_config_xml};
pub use http::{
    CopyRequest, SlowAllowance, conditional_header, is_copy, is_framed, router, signed_only_header,
    unsupported_param, unsupported_write_header,
};
pub use index::{
    BackupCopyReader, CheckedCopy, CopyFault, PartListRow, PartsByFile, ReleaseCandidate, SegRef,
    check_backup_copy, judge_backup_copy,
};
pub use sigv4::{presign, sign_header, verify_header, verify_presigned};
#[cfg(feature = "test-support")]
pub use store::ReadFault;
pub use store::{
    Altered, BackupJob, BackupStanding, BackupView, CompleteOptions, GroupSent, GroupUpload,
    ListPage, ListV2Page, LocalObject, MAX_NOT_BACKED_UP_LISTED, MarkOutcome, MoveJob,
    MultipartUpload, NamedObject, NotBackedUp, ObjectBody, ObjectChange, ObjectChangedHook,
    ObjectError, ObjectMeta, ObjectStore, OpenOptions, OverdueFiles, PendingSend, PutOptions,
    Readied, RemoteCopy, RemoteGarbage, RemotePlacement, RemoteReader, RemoteRecord,
    RemoteRetiredHook, RemoteState, RestoreOutcome, SentSegment, SettlePage, StorageClass,
    SwapOutcome, TierUsage, UnnamedSegment, ViewPart, WaitingFile, WaitingFiles, WaitingPage,
    let_go, new_segment_id, ready_open_indexes,
};
