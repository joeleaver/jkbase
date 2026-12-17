//! Timestamps as S3 writes them. Everything here is whole Unix seconds, UTC.

use crate::{Error, Result};
use chrono::{DateTime, SecondsFormat, Utc};

/// `2026-12-18T00:00:00.000Z` (retention dates, listings).
pub fn to_iso8601(unix: u64) -> Result<String> {
    let secs =
        i64::try_from(unix).map_err(|_| Error::Protocol(format!("time {unix} out of range")))?;
    DateTime::<Utc>::from_timestamp(secs, 0)
        .map(|d| d.to_rfc3339_opts(SecondsFormat::Millis, true))
        .ok_or_else(|| Error::Protocol(format!("time {unix} out of range")))
}

/// Parse an ISO 8601 / RFC 3339 time; sub-second parts are truncated.
pub fn from_iso8601(s: &str) -> Result<u64> {
    DateTime::parse_from_rfc3339(s.trim())
        .ok()
        .and_then(|d| u64::try_from(d.timestamp()).ok())
        .ok_or_else(|| Error::Protocol(format!("bad timestamp {s:?}")))
}

/// Parse an HTTP date (`Last-Modified`).
pub fn from_http_date(s: &str) -> Result<u64> {
    DateTime::parse_from_rfc2822(s.trim())
        .ok()
        .and_then(|d| u64::try_from(d.timestamp()).ok())
        .ok_or_else(|| Error::Protocol(format!("bad http date {s:?}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        assert_eq!(
            to_iso8601(1_766_016_000).unwrap(),
            "2025-12-18T00:00:00.000Z"
        );
        assert_eq!(
            from_iso8601("2025-12-18T00:00:00.000Z").unwrap(),
            1_766_016_000
        );
        assert_eq!(
            from_iso8601("2025-12-18T00:00:00.999Z").unwrap(),
            1_766_016_000
        );
        assert_eq!(
            from_iso8601("2025-12-18T01:00:00+01:00").unwrap(),
            1_766_016_000
        );
        assert_eq!(
            from_http_date("Thu, 18 Dec 2025 00:00:00 GMT").unwrap(),
            1_766_016_000
        );
        assert!(from_iso8601("yesterday").is_err());
        assert!(from_iso8601("1960-01-01T00:00:00Z").is_err());
    }
}
