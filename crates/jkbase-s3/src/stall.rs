//! Telling an upload that is slow from one that stands still. reqwest's read timeout runs from the
//! request's start until its answer, sending the body included, so with it every upload that takes
//! longer fails, however well it goes: a big file over a slow line, or read under a rate limit.

use crate::{Error, Result};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;

/// Nothing moving for this long is a stall (shorter in tests).
pub(crate) const STALL: Duration = Duration::from_secs(120);

/// When an upload last got on: a chunk of its body was handed over. Clones share it.
#[derive(Clone)]
pub(crate) struct Progress(Arc<Mutex<Instant>>);

impl Progress {
    pub(crate) fn new() -> Self {
        Self(Arc::new(Mutex::new(Instant::now())))
    }

    pub(crate) fn made(&self) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = Instant::now();
    }

    /// `sending`, given up with [`Error::Stalled`] once nothing was [`made`](Self::made) for
    /// `stall`: the provider takes no more of the body, or has it all and doesn't answer.
    pub(crate) async fn watch<T>(
        &self,
        stall: Duration,
        sending: impl Future<Output = T>,
    ) -> Result<T> {
        let stalled = async {
            loop {
                let until = *self.0.lock().unwrap_or_else(|p| p.into_inner()) + stall;
                if Instant::now() >= until {
                    return;
                }
                tokio::time::sleep_until(until).await;
            }
        };
        tokio::select! {
            biased;
            done = sending => Ok(done),
            () = stalled => Err(Error::Stalled),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{S3Client, S3Config, StorageClass};
    use jkbase_pace::ReadLimit;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test(start_paused = true)]
    async fn a_slow_upload_goes_on_and_a_stalled_one_ends() {
        let progress = Progress::new();
        let start = Instant::now();
        let slow = async {
            for _ in 0..60 {
                tokio::time::sleep(STALL - Duration::from_secs(1)).await;
                progress.made();
            }
        };
        progress.watch(STALL, slow).await.unwrap();
        assert!(start.elapsed() > STALL * 59);

        let start = Instant::now();
        let stuck = progress.watch(STALL, std::future::pending::<()>()).await;
        assert!(matches!(stuck, Err(Error::Stalled)));
        assert_eq!(start.elapsed(), STALL);
    }

    /// A provider that takes uploads, each with `answer` or not.
    async fn provider(answers: bool) -> String {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = l.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut got = Vec::new();
                    while !got.ends_with(b"the end") {
                        if s.read_buf(&mut got).await.unwrap_or(0) == 0 {
                            return;
                        }
                    }
                    if answers {
                        let ok =
                            b"HTTP/1.1 200 OK\r\nx-amz-version-id: v1\r\ncontent-length: 0\r\n\r\n";
                        let _ = s.write_all(ok).await;
                    }
                    let _ = s.read_buf(&mut got).await;
                });
            }
        });
        format!("http://{addr}")
    }

    /// Read under a limit, an upload takes longer than the longest stall and succeeds; and every
    /// time the file is read counts. One the provider doesn't answer fails.
    #[tokio::test]
    async fn an_upload_may_take_longer_than_a_stall() {
        let stall = Duration::from_millis(400);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f");
        let mut body = vec![7u8; 2_000_000];
        body.extend_from_slice(b"the end");
        std::fs::write(&file, &body).unwrap();
        let client = async |answers| {
            let cfg = S3Config {
                endpoint: provider(answers).await,
                region: "r".into(),
                bucket: "b".into(),
                access_key: "AK".into(),
                secret_key: "SK".into(),
                allow_http: true,
                forbid_host: None,
            };
            S3Client::stalling_after(cfg, stall).unwrap()
        };
        let limit = ReadLimit::bytes_per_sec(2_000_000);
        let s3 = client(true).await.with_read_limit(limit.clone());
        let start = Instant::now();
        let put = s3.put_file("k", &file, StorageClass::Standard).await;
        assert_eq!(put.unwrap().version_id, "v1");
        assert!(start.elapsed() > stall * 3, "{:?}", start.elapsed());
        assert_eq!(limit.taken(), 2 * body.len() as u64, "digests, then body");

        let s3 = client(false).await;
        let req = crate::Req {
            method: reqwest::Method::PUT,
            key: Some("k"),
            query: vec![],
            headers: vec![],
            payload_sha256: crate::EMPTY_SHA256.into(),
            body: crate::Body::File {
                path: file.clone(),
                offset: 0,
                len: body.len() as u64,
            },
        };
        let stuck = s3.send_once(&req).await;
        assert!(matches!(stuck, Err(Error::Stalled)), "{stuck:?}");
    }
}
