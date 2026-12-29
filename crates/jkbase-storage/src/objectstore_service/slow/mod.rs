//! The slow storage tier at the tenant-facing front (docs/cold-storage-tier-design.md,
//! "Customer objects", "Metering, quota and money", "Deletion", "Abuse"). The engine stores the
//! class and keeps the per-tier totals; this is where a write's class is decided, a slow write is
//! charged against its owner's budget, slow reads are capped and metered, early deletions reach
//! the ledger, and a removed root hands its remote segments to the delete queue first.
//!
//! **Slow objects are never public** (Joe, 2026-12-17): no anonymous path serves one, whatever a
//! config says, and a signed link to one lives at most [`reads::PRESIGN_SLOW_MAX_SECS`]. Today
//! the S3 front refuses every anonymous request before it resolves a project, and no files host
//! or CDN fronts the store; `[storage.public]` refuses a deploy overlapping a slow prefix
//! (`jkbase_common::config::StorageConfig`).

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};

pub(super) mod budget;
pub(super) mod class;
pub mod handover;
pub(crate) mod ledger;
pub(super) mod read_meter;
pub(super) mod reads;
pub mod tier;
pub(super) mod write_gate;

pub(super) use budget::SlowBudgets;

/// What the slow-tier gates need of a verified SigV4 request.
#[derive(Clone, Copy)]
pub(super) struct SigReq<'a> {
    pub method: &'a str,
    /// Percent-decoded, as the signature covered it.
    pub path: &'a str,
    pub query: &'a [(String, String)],
    pub is_presigned: bool,
    /// The bytes a write stores: what it declares, or a copy's source has.
    pub len: Option<u64>,
}

/// A slow-tier refusal, rendered as S3 XML for the SigV4 path or JSON for the console.
#[derive(Debug, Clone)]
pub(super) struct SlowRefusal {
    pub status: StatusCode,
    /// The S3 error code (see each constructor for why it is the right one).
    pub code: &'static str,
    pub msg: String,
}

impl SlowRefusal {
    pub fn s3(&self) -> Response {
        super::s3::s3_error(self.status, self.code, &self.msg)
    }

    pub fn json(&self) -> Response {
        (
            self.status,
            Json(serde_json::json!({ "error": self.msg, "code": self.code })),
        )
            .into_response()
    }

    /// A check couldn't be made (a store or index read failed, a sibling project is being
    /// deleted). Retryable: S3 clients back off and retry `503 SlowDown`.
    pub fn unavailable(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            code: "SlowDown",
            msg: msg.into(),
        }
    }
}
