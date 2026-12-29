//! Slow reads: a monthly cap per project (`slow_read_bytes_per_month`; 0 = no slow reads), the
//! gate that charges it, and the short life of a signed link to a slow object.
//!
//! A response's full length is charged when it starts, so a client that hangs up early is
//! over-, never under-, counted; what a moved object's provider fetches cost beyond that is
//! added by [`read_meter`](super::read_meter), as are the figure and its lock.

use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use jkbase_control::store::QuotaLimits;
use std::sync::Arc;

use super::class::STORAGE_CLASS_HEADER;
use super::read_meter::{ChargeRefused, ReadScope, metered};
use super::{SigReq, SlowRefusal};
use crate::objectstore_service::ObjectStoreService;
use crate::objectstore_service::request::now_secs;

/// Longest life a presigned URL may have for a slow object: one hour. Long enough for a browser
/// download or a script's fetch to start (S3 SDKs default to 15 minutes); short enough that a
/// link pasted into a forum dies before it spreads — slow storage is cheap, and cheap storage
/// with sharing is what gets a provider account suspended (design, "Abuse"). Re-signing needs
/// the tenant's secret, and every read through any link still counts against the monthly cap.
pub(in crate::objectstore_service) const PRESIGN_SLOW_MAX_SECS: u64 = 3600;

/// Refuse a presigned request for a slow object whose link lives longer than
/// [`PRESIGN_SLOW_MAX_SECS`]. `400 AuthorizationQueryParametersError` is what S3 answers for an
/// `X-Amz-Expires` out of range.
///
/// The life is measured from the EARLIER of the signed date and `now`: SigV4 accepts an
/// `X-Amz-Date` up to 300 s ahead, so a link dated in the future is usable from now on, and
/// `X-Amz-Expires` alone would let it live that much longer. A date or expiry that doesn't
/// parse can't have passed SigV4; refused all the same.
pub(in crate::objectstore_service) fn check_presign_life(
    query: &[(String, String)],
    now: u64,
) -> Result<(), SlowRefusal> {
    let get = |name: &str| {
        query
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    };
    let Some(expires) = get("X-Amz-Expires") else {
        return Ok(());
    };
    let signed = get("X-Amz-Date").and_then(parse_amz_date);
    let fits = match (expires.parse::<u64>(), signed) {
        (Ok(expires), Some(signed)) => {
            signed.saturating_add(expires) <= signed.min(now).saturating_add(PRESIGN_SLOW_MAX_SECS)
        }
        _ => false,
    };
    if fits {
        return Ok(());
    }
    Err(SlowRefusal {
        status: StatusCode::BAD_REQUEST,
        code: "AuthorizationQueryParametersError",
        msg: format!(
            "a presigned URL for a STANDARD_IA object may live at most \
             {PRESIGN_SLOW_MAX_SECS} seconds"
        ),
    })
}

/// `YYYYMMDDTHHMMSSZ` (SigV4's `X-Amz-Date`) as unix seconds.
fn parse_amz_date(s: &str) -> Option<u64> {
    let t = chrono::NaiveDateTime::parse_from_str(s, "%Y%m%dT%H%M%SZ").ok()?;
    u64::try_from(t.and_utc().timestamp()).ok()
}

/// Whether an engine response serves a slow object (GET/HEAD set the class header only for a
/// class other than STANDARD, as S3 does).
pub(in crate::objectstore_service) fn is_slow_object_response(headers: &HeaderMap) -> bool {
    headers
        .get(STORAGE_CLASS_HEADER)
        .is_some_and(|v| v.as_bytes() == b"STANDARD_IA")
}

/// The cap's refusal: `403 QuotaExceeded` (S3 has no read-quota code; a 403 is not retried by
/// SDKs, and retrying can't help before the month turns, as with the bandwidth cap).
pub(in crate::objectstore_service) fn over_read_cap(cap: u64) -> SlowRefusal {
    SlowRefusal {
        status: StatusCode::FORBIDDEN,
        code: "QuotaExceeded",
        msg: format!(
            "slow-tier read quota reached for this month: cap is {cap} bytes; it resets at the \
             start of the next UTC month"
        ),
    }
}

impl ObjectStoreService {
    /// Charge `bytes` of slow reads to `project_id` this month, or refuse when they would pass
    /// its cap.
    pub(in crate::objectstore_service) fn charge_slow_read(
        &self,
        project_id: &str,
        quota: &QuotaLimits,
        bytes: u64,
    ) -> Result<(), SlowRefusal> {
        let cap = quota.slow_read_bytes_per_month;
        if cap == 0 {
            return Err(over_read_cap(cap));
        }
        self.slow_months
            .charge(project_id, cap, bytes)
            .map_err(|r| match r {
                ChargeRefused::OverCap => over_read_cap(cap),
                ChargeRefused::Unavailable(r) => r,
            })
    }

    /// The SigV4 path's gate on a GET/HEAD response the engine built in `scope` (its body not
    /// yet read): for a slow object, enforce a presigned link's life and charge a GET's length.
    /// A charged response's body goes on reporting to `scope`; any other response settles what
    /// the scope fetched now, uncapped (fetched, so billed, whether or not it is sent). A
    /// refused response is dropped unread, which releases the object's pinned segments.
    pub(in crate::objectstore_service) fn gate_slow_read(
        &self,
        project_id: &str,
        quota: &QuotaLimits,
        sig: SigReq<'_>,
        resp: Response,
        scope: &Arc<ReadScope>,
    ) -> Response {
        match self.slow_read_decision(project_id, quota, sig, &resp, scope) {
            Gate::Charged => {
                scope.lift_limit();
                metered(resp, scope.clone(), self.slow_months.clone(), project_id)
            }
            other => {
                let (fetched, _) = scope.take();
                self.slow_months.record(project_id, fetched);
                match other {
                    Gate::Refused(r) => r.s3(),
                    _ => resp,
                }
            }
        }
    }

    fn slow_read_decision(
        &self,
        project_id: &str,
        quota: &QuotaLimits,
        sig: SigReq<'_>,
        resp: &Response,
        scope: &ReadScope,
    ) -> Gate {
        if scope.was_refused() {
            // The engine answered 500 for the read the cap refused before fetching it.
            return Gate::Refused(over_read_cap(quota.slow_read_bytes_per_month));
        }
        let method = sig.method;
        let served = matches!(resp.status(), StatusCode::OK | StatusCode::PARTIAL_CONTENT);
        if !matches!(method, "GET" | "HEAD") || !served || !is_slow_object_response(resp.headers())
        {
            return Gate::Pass;
        }
        if sig.is_presigned
            && let Err(r) = check_presign_life(sig.query, now_secs())
        {
            return Gate::Refused(r);
        }
        if method == "HEAD" {
            return Gate::Pass;
        }
        let Some(len) = resp
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
        else {
            return Gate::Refused(SlowRefusal::unavailable("slow read without a length"));
        };
        match self.charge_slow_read(project_id, quota, len) {
            Ok(()) => Gate::Charged,
            Err(r) => Gate::Refused(r),
        }
    }
}

/// What the gate does with a response.
enum Gate {
    /// Not a slow read to charge: sent as is.
    Pass,
    /// A slow GET, its length charged.
    Charged,
    Refused(SlowRefusal),
}
