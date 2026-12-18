//! Slow reads: a monthly cap per project (`slow_read_bytes_per_month`; 0 = no slow reads), the
//! metering behind it, and the short life of a signed link to a slow object.
//!
//! **Metered as bytes served, for now.** Until the mover lands (PR4) every slow object is still
//! on local disk, so nothing is fetched from a provider and the bytes sent are the only measure.
//! The design meters provider bytes fetched, so many tiny ranged reads can't cost us more than
//! we count; PR4's remote reader switches this to that figure. A response's full length is
//! charged when it starts, so a client that hangs up early is over-, never under-, counted.
//!
//! **A hard cap.** The month's figure is seeded once from the usage table and then kept here,
//! in the project's entry, under a lock that both checks and charges: concurrent reads can't
//! together pass it. This process is the only writer of slow-read usage.

use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use jkbase_control::store::{QuotaLimits, month_start_epoch};
use tracing::warn;

use super::class::STORAGE_CLASS_HEADER;
use super::{SigReq, SlowRefusal};
use crate::objectstore_service::request::now_secs;
use crate::objectstore_service::{ObjectStoreService, ProjectEntry};

/// Longest life a presigned URL may have for a slow object: one hour. Long enough for a browser
/// download or a script's fetch to start (S3 SDKs default to 15 minutes); short enough that a
/// link pasted into a forum dies before it spreads — slow storage is cheap, and cheap storage
/// with sharing is what gets a provider account suspended (design, "Abuse"). Re-signing needs
/// the tenant's secret, and every read through any link still counts against the monthly cap.
pub(in crate::objectstore_service) const PRESIGN_SLOW_MAX_SECS: u64 = 3600;

/// A project's slow-read bytes for one UTC month.
#[derive(Debug, Clone, Copy)]
pub(in crate::objectstore_service) struct SlowReadMonth {
    month_start: u64,
    used: u64,
}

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

impl ObjectStoreService {
    /// Charge `bytes` of slow reads to `project_id` this month, or refuse when they would pass
    /// its cap: `403 QuotaExceeded` (S3 has no read-quota code; a 403 is not retried by SDKs, and
    /// retrying can't help before the month turns, as with the bandwidth cap).
    pub(in crate::objectstore_service) fn charge_slow_read(
        &self,
        entry: &ProjectEntry,
        project_id: &str,
        quota: &QuotaLimits,
        bytes: u64,
    ) -> Result<(), SlowRefusal> {
        let cap = quota.slow_read_bytes_per_month;
        let refused = || SlowRefusal {
            status: StatusCode::FORBIDDEN,
            code: "QuotaExceeded",
            msg: format!(
                "slow-tier read quota reached for this month: cap is {cap} bytes; it resets at \
                 the start of the next UTC month"
            ),
        };
        if cap == 0 {
            return Err(refused());
        }
        let now = now_secs();
        let month_start = month_start_epoch(now);
        {
            let mut m = entry.slow_reads.lock().unwrap_or_else(|p| p.into_inner());
            let used = match *m {
                Some(s) if s.month_start == month_start => s.used,
                _ => match self.control.sum_month_to_date(project_id, month_start) {
                    Ok(mtd) => mtd.slow_read_bytes,
                    Err(e) => {
                        warn!(project = %project_id, error = %e, "slow reads: usage unreadable");
                        return Err(SlowRefusal::unavailable(
                            "the slow-tier read quota can't be checked; try again later",
                        ));
                    }
                },
            };
            let after = used.saturating_add(bytes);
            if after > cap {
                *m = Some(SlowReadMonth { month_start, used });
                return Err(refused());
            }
            *m = Some(SlowReadMonth {
                month_start,
                used: after,
            });
        }
        if let Err(e) = self.control.add_slow_read_usage(project_id, now, bytes) {
            // Counted here for the cap all the same; the bill misses it, which the log shows.
            warn!(project = %project_id, bytes, error = %e, "slow reads: usage not recorded");
        }
        Ok(())
    }

    /// The SigV4 path's gate on a GET/HEAD response the engine built (its body not yet read):
    /// for a slow object, enforce a presigned link's life and charge a GET's length. A refused
    /// response is dropped unread, which releases the object's pinned segments.
    pub(in crate::objectstore_service) fn gate_slow_read(
        &self,
        entry: &ProjectEntry,
        project_id: &str,
        quota: &QuotaLimits,
        sig: SigReq<'_>,
        resp: Response,
    ) -> Response {
        let method = sig.method;
        let served = matches!(resp.status(), StatusCode::OK | StatusCode::PARTIAL_CONTENT);
        if !matches!(method, "GET" | "HEAD") || !served || !is_slow_object_response(resp.headers())
        {
            return resp;
        }
        if sig.is_presigned
            && let Err(r) = check_presign_life(sig.query, now_secs())
        {
            return r.s3();
        }
        if method == "HEAD" {
            return resp;
        }
        let Some(len) = resp
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
        else {
            return SlowRefusal::unavailable("slow read without a length").s3();
        };
        match self.charge_slow_read(entry, project_id, quota, len) {
            Ok(()) => resp,
            Err(r) => r.s3(),
        }
    }
}
