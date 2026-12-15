//! Reading a request body under a [`Ticket`]: every chunk is reserved as it arrives, and the
//! client must keep up a minimum rate.
//!
//! The rate is what makes holding a reservation (or a connection) cost the holder something. A
//! client gets [`BODY_GRACE`] to start, then must stay ahead of [`MIN_BODY_RATE`]: its next
//! chunk is due by `start + grace + received / rate`. Bytes already sent buy time, so a fast
//! client that pauses is fine; one that trickles a byte every few seconds is cut off within the
//! grace, and one that sends a lot then stalls holds only what it sent (counted against its own
//! share) and for at most [`BODY_READ_TIMEOUT`].

use std::time::Duration;

use axum::http::StatusCode;
use axum::response::Response;
use bytes::Bytes;
use http_body_util::BodyExt;
use tokio::time::Instant;

use super::admission::{Refused, Ticket};
use super::error;

/// The whole body must arrive within this. 15 MiB in two minutes is ~128 KiB/s.
pub const BODY_READ_TIMEOUT: Duration = Duration::from_secs(120);
/// Time to the first byte, and the slack the rate floor is measured from.
pub const BODY_GRACE: Duration = Duration::from_secs(10);
/// The floor, in bytes per second, a body must keep above after [`BODY_GRACE`].
pub const MIN_BODY_RATE: u64 = 8 * 1024;

/// A body received in full: its chunks as they came (joined only once parse budget is held).
pub struct Received {
    pub chunks: Vec<Bytes>,
    pub len: usize,
}

impl Received {
    pub fn concat(self) -> Bytes {
        match self.chunks.len() {
            0 => Bytes::new(),
            1 => self.chunks.into_iter().next().unwrap_or_default(),
            _ => {
                let mut v = Vec::with_capacity(self.len);
                for c in self.chunks {
                    v.extend_from_slice(&c);
                }
                v.into()
            }
        }
    }
}

/// When the chunk after `received` bytes is due.
fn next_due(start: Instant, received: usize) -> Instant {
    let earned = Duration::from_secs_f64(received as f64 / MIN_BODY_RATE as f64);
    (start + BODY_GRACE + earned).min(start + BODY_READ_TIMEOUT)
}

/// Read at most `max` bytes, reserving each chunk on `ticket`.
pub(crate) async fn read_body(
    body: axum::body::Body,
    max: usize,
    ticket: &mut Ticket,
) -> Result<Received, Response> {
    let mut body = body;
    let start = Instant::now();
    let mut got = Received {
        chunks: Vec::new(),
        len: 0,
    };
    loop {
        let frame = match tokio::time::timeout_at(next_due(start, got.len), body.frame()).await {
            Err(_) => {
                return Err(error(
                    StatusCode::REQUEST_TIMEOUT,
                    "timeout",
                    "request body not received in time",
                ));
            }
            Ok(None) => return Ok(got),
            Ok(Some(Err(_))) => {
                return Err(error(
                    StatusCode::BAD_REQUEST,
                    "bad_body",
                    "request body could not be read",
                ));
            }
            Ok(Some(Ok(f))) => f,
        };
        let Ok(data) = frame.into_data() else {
            continue; // trailers
        };
        if got.len + data.len() > max {
            return Err(error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "too_large",
                "request body too large",
            ));
        }
        if let Err(r) = ticket.reserve(data.len()) {
            return Err(refused(r));
        }
        got.len += data.len();
        got.chunks.push(data);
    }
}

/// The answer for a [`Refused`] admission or reservation.
pub(crate) fn refused(r: Refused) -> Response {
    match r {
        Refused::Client => error(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_requests",
            "too many requests in progress from this client; retry shortly",
        ),
        Refused::Full => error(
            StatusCode::SERVICE_UNAVAILABLE,
            "busy",
            "too many requests in progress; retry shortly",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rate_floor_is_earned_by_bytes() {
        let t0 = Instant::now();
        assert_eq!(next_due(t0, 0), t0 + BODY_GRACE);
        let ten_secs = (10 * MIN_BODY_RATE) as usize;
        assert_eq!(
            next_due(t0, ten_secs),
            t0 + BODY_GRACE + Duration::from_secs(10)
        );
        assert_eq!(next_due(t0, 15 << 20), t0 + BODY_READ_TIMEOUT);
    }
}
