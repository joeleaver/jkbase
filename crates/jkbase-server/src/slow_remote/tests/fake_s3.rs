//! An in-process versioned S3 bucket, enough of one for the slow tier: PUT (minting numeric
//! version ids, as OVH does), HEAD/GET of a version with a Range, DELETE of a version, and
//! `?versions` listings. No signature check. Tests reach into its state to corrupt, remove,
//! backdate or refuse.

use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug)]
pub(crate) struct FakeVersion {
    pub(crate) id: String,
    /// `None` for a delete marker.
    pub(crate) data: Option<Vec<u8>>,
    pub(crate) last_modified: u64,
    pub(crate) class: String,
}

/// How GETs and HEADs of one object fail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unclear {
    /// Never answered.
    Hangs,
    /// 403.
    Refused,
    /// The HEAD answers well, and no GET is.
    Unread,
    /// The HEAD answers well, and a GET ends halfway, its connection cut.
    CutShort,
}

#[derive(Default)]
pub(crate) struct FakeState {
    /// key → versions, oldest first.
    pub(crate) objects: BTreeMap<String, Vec<FakeVersion>>,
    next: u64,
    /// Until when a version is locked, if that was extended.
    locks: HashMap<(String, String), u64>,
    /// Every PUT answers 403 (a copy that can't be written).
    pub(crate) refuse_puts: bool,
    /// Every GET and HEAD answers 403 (a copy that can't be read).
    pub(crate) refuse_gets: bool,
    /// Every DELETE answers 403.
    pub(crate) refuse_deletes: bool,
    /// The next PUT signals `arrived`, then waits for `release` before it stores anything.
    pub(crate) hold_put: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    /// PUTs received, refused and held ones included.
    pub(crate) puts: usize,
    /// `hold_put` and `refuse_puts_after` let this many PUTs through first.
    pub(crate) puts_allowed: usize,
    /// Every PUT after the first `puts_allowed` answers 403.
    pub(crate) refuse_puts_after: bool,
    /// Every PUT of more bytes than this answers 403.
    pub(crate) refuse_puts_over: Option<usize>,
    /// Every ranged GET takes this long, counted in `gets_in_flight` meanwhile.
    pub(crate) slow_gets: Option<std::time::Duration>,
    pub(crate) gets_in_flight: usize,
    /// The most ranged GETs ever in flight at once while `slow_gets` was set.
    pub(crate) max_gets_in_flight: usize,
    /// Ranged GETs answered (each a provider request a read or a check made).
    pub(crate) range_gets: usize,
    /// GET and HEAD requests received, refused ones included.
    pub(crate) gets: usize,
    /// GETs past this many are never answered.
    pub(crate) hang_gets_past: Option<usize>,
    /// GETs left unanswered by `hang_gets_past`, those since dropped included.
    pub(crate) hung_gets: usize,
    /// The next ranged GET sends this many body bytes, signals the `Notify`, then stalls
    /// forever (a read cut off mid-body by whoever drops it).
    pub(crate) stall_get_body: Option<(usize, Arc<tokio::sync::Notify>)>,
    /// The next this many HEADs of data files (`o/`) answer 404, as if they were never stored.
    pub(crate) miss_heads: usize,
    /// HEAD requests received.
    pub(crate) heads: usize,
    /// Objects of which nothing clear is told, by key.
    pub(crate) unclear: BTreeMap<String, Unclear>,
    /// `?versions` listings answered (each one page).
    pub(crate) lists: usize,
    /// Entries per listing page, at most: 0 is S3's 1000.
    pub(crate) page: usize,
    /// The bucket's Compliance default retention in days; 0, no Object Lock.
    pub(crate) lock_days: u64,
    /// Every listing answers 403 (a key whose policy lacks it).
    pub(crate) refuse_lists: bool,
    /// Every listing answers 200 with this body.
    pub(crate) list_body: Option<String>,
    /// Names listings leave out, though the bucket holds them.
    pub(crate) unlisted: std::collections::BTreeSet<String>,
}

impl FakeState {
    fn mint(&mut self) -> String {
        self.next += 1;
        format!("{}", 1_700_000_000_000_000u64 + self.next)
    }

    /// Store a new version of `key` (tests use it to leave strays).
    pub(crate) fn put(&mut self, key: &str, data: Vec<u8>, last_modified: u64) -> String {
        let id = self.mint();
        self.objects
            .entry(key.to_string())
            .or_default()
            .push(FakeVersion {
                id: id.clone(),
                data: Some(data),
                last_modified,
                class: "STANDARD".into(),
            });
        id
    }

    /// Add a delete marker to `key`, as a delete without a version does.
    pub(crate) fn delete_marker(&mut self, key: &str) {
        let id = self.mint();
        self.objects
            .entry(key.to_string())
            .or_default()
            .push(FakeVersion {
                id,
                data: None,
                last_modified: super::super::now_secs(),
                class: String::new(),
            });
    }

    /// Every (key, version) held, markers included.
    pub(crate) fn versions(&self) -> usize {
        self.objects.values().map(Vec::len).sum()
    }

    pub(crate) fn only_version(&mut self, key: &str) -> &mut FakeVersion {
        let v = self.objects.get_mut(key).expect("key");
        assert_eq!(v.len(), 1, "{key}");
        &mut v[0]
    }
}

pub(crate) struct FakeS3 {
    pub(crate) state: Arc<Mutex<FakeState>>,
    pub(crate) endpoint: String,
    pub(crate) bucket: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for FakeS3 {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl FakeS3 {
    pub(crate) async fn start(bucket: &str) -> Self {
        let state = Arc::new(Mutex::new(FakeState::default()));
        let app = axum::Router::new()
            .fallback(handle)
            .with_state((state.clone(), bucket.to_string()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            state,
            endpoint: format!("http://{addr}"),
            bucket: bucket.to_string(),
            task,
        }
    }

    pub(crate) fn client(&self) -> jkbase_s3::S3Client {
        jkbase_s3::S3Client::new(jkbase_s3::S3Config {
            endpoint: self.endpoint.clone(),
            region: "test".into(),
            bucket: self.bucket.clone(),
            access_key: "AK".into(),
            secret_key: "SK".into(),
            allow_http: true,
            forbid_host: None,
        })
        .unwrap()
    }

    pub(crate) fn state(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.state.lock().unwrap()
    }
}

fn error(status: StatusCode, code: &str) -> Response {
    let body = format!("<Error><Code>{code}</Code><Message>{code}</Message></Error>");
    (status, [("content-type", "application/xml")], body).into_response()
}

fn http_date(t: u64) -> String {
    DateTime::<Utc>::from_timestamp(t as i64, 0)
        .unwrap()
        .to_rfc2822()
}

fn query(req: &Request) -> HashMap<String, String> {
    req.uri()
        .query()
        .unwrap_or("")
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect()
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let h = std::str::from_utf8(&b[i + 1..i + 3]).unwrap();
            out.push(u8::from_str_radix(h, 16).unwrap());
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

fn range_of(h: &HeaderMap) -> Option<(u64, u64)> {
    let r = h.get("range")?.to_str().ok()?.strip_prefix("bytes=")?;
    let (a, b) = r.split_once('-')?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

async fn handle(
    State((state, bucket)): State<(Arc<Mutex<FakeState>>, String)>,
    req: Request,
) -> Response {
    let path = percent_decode(req.uri().path());
    let q = query(&req);
    let method = req.method().clone();
    let headers = req.headers().clone();
    let Some(rest) = path.strip_prefix(&format!("/{bucket}/")) else {
        return error(StatusCode::NOT_FOUND, "NoSuchBucket");
    };
    let key = rest.to_string();
    let body: Bytes = axum::body::to_bytes(req.into_body(), usize::MAX)
        .await
        .unwrap();
    let mut refuse_put = false;
    if method == Method::PUT {
        let hold = {
            let mut s = state.lock().unwrap();
            s.puts += 1;
            let past = s.puts > s.puts_allowed;
            refuse_put =
                past && s.refuse_puts_after || s.refuse_puts_over.is_some_and(|n| body.len() > n);
            if past { s.hold_put.take() } else { None }
        };
        if let Some((arrived, release)) = hold {
            arrived.notify_one();
            release.notified().await;
        }
    }
    let delay = state.lock().unwrap().slow_gets;
    if let Some(d) = delay
        && method == Method::GET
        && headers.contains_key("range")
    {
        {
            let mut s = state.lock().unwrap();
            s.gets_in_flight += 1;
            s.max_gets_in_flight = s.max_gets_in_flight.max(s.gets_in_flight);
        }
        tokio::time::sleep(d).await;
        state.lock().unwrap().gets_in_flight -= 1;
    }
    let hang = {
        let mut s = state.lock().unwrap();
        s.gets += usize::from(matches!(method, Method::GET | Method::HEAD));
        let unclear = s.unclear.get(&key).copied();
        let hang = method == Method::GET && s.hang_gets_past.is_some_and(|n| s.gets > n);
        let hang = match (unclear, &method) {
            (Some(Unclear::Hangs), &Method::GET | &Method::HEAD)
            | (Some(Unclear::Unread), &Method::GET) => true,
            _ => hang,
        };
        s.hung_gets += usize::from(hang);
        hang
    };
    if hang {
        std::future::pending::<()>().await;
    }
    let mut s = state.lock().unwrap();
    if method == Method::HEAD {
        s.heads += 1;
        if key.starts_with("o/") && s.miss_heads > 0 {
            s.miss_heads -= 1;
            return error(StatusCode::NOT_FOUND, "NoSuchKey");
        }
    }
    if method == Method::GET && headers.contains_key("range") {
        s.range_gets += 1;
    }
    if key.is_empty() && method == Method::GET && q.contains_key("object-lock") {
        let days = s.lock_days;
        if days == 0 {
            return error(
                StatusCode::NOT_FOUND,
                "ObjectLockConfigurationNotFoundError",
            );
        }
        let xml = format!(
            "<ObjectLockConfiguration><ObjectLockEnabled>Enabled</ObjectLockEnabled><Rule>\
             <DefaultRetention><Mode>COMPLIANCE</Mode><Days>{days}</Days></DefaultRetention>\
             </Rule></ObjectLockConfiguration>"
        );
        return (StatusCode::OK, xml).into_response();
    }
    if key.is_empty() && method == Method::GET && q.contains_key("versions") {
        s.lists += 1;
        if s.refuse_lists {
            return error(StatusCode::FORBIDDEN, "AccessDenied");
        }
        if let Some(body) = &s.list_body {
            return (StatusCode::OK, body.clone()).into_response();
        }
        return list(&s, &q);
    }
    let version = q.get("versionId").cloned();
    if q.contains_key("retention") {
        return retention(&mut s, &method, (key, version.unwrap_or_default()), &body);
    }
    match method {
        Method::PUT => {
            if s.refuse_puts || refuse_put {
                return error(StatusCode::FORBIDDEN, "AccessDenied");
            }
            let class = headers
                .get("x-amz-storage-class")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("STANDARD")
                .to_string();
            let id = s.put(&key, body.to_vec(), super::super::now_secs());
            s.objects.get_mut(&key).unwrap().last_mut().unwrap().class = class;
            (StatusCode::OK, [("x-amz-version-id", id)]).into_response()
        }
        Method::DELETE => {
            if s.refuse_deletes {
                return error(StatusCode::FORBIDDEN, "AccessDenied");
            }
            let Some(v) = version else {
                s.delete_marker(&key);
                return StatusCode::NO_CONTENT.into_response();
            };
            if let Some(list) = s.objects.get_mut(&key) {
                list.retain(|x| x.id != v);
                if list.is_empty() {
                    s.objects.remove(&key);
                }
            }
            StatusCode::NO_CONTENT.into_response()
        }
        Method::GET | Method::HEAD => {
            let unclear = s.unclear.get(&key).copied();
            if s.refuse_gets || unclear == Some(Unclear::Refused) {
                return error(StatusCode::FORBIDDEN, "AccessDenied");
            }
            let found = s.objects.get(&key).and_then(|l| match &version {
                Some(v) => l.iter().find(|x| &x.id == v),
                None => l.last(),
            });
            let Some(FakeVersion {
                id,
                data: Some(data),
                last_modified,
                class,
            }) = found.cloned()
            else {
                return error(StatusCode::NOT_FOUND, "NoSuchKey");
            };
            let common = [
                ("x-amz-version-id", id),
                ("last-modified", http_date(last_modified)),
                ("x-amz-storage-class", class),
            ];
            if method == Method::HEAD {
                let mut r = (StatusCode::OK, common).into_response();
                r.headers_mut().insert("content-length", data.len().into());
                *r.body_mut() = Body::empty();
                return r;
            }
            if unclear == Some(Unclear::CutShort) {
                let half = Bytes::from(data[..data.len() / 2].to_vec());
                let cut = std::io::Error::other("cut");
                let body = futures_util::stream::iter([Ok(half), Err(cut)]);
                return (StatusCode::OK, common, Body::from_stream(body)).into_response();
            }
            match range_of(&headers) {
                Some((a, b)) => {
                    let total = data.len() as u64;
                    if a >= total {
                        return error(StatusCode::RANGE_NOT_SATISFIABLE, "InvalidRange");
                    }
                    let b = b.min(total - 1);
                    let cr = format!("bytes {a}-{b}/{total}");
                    let chunk = data[a as usize..=b as usize].to_vec();
                    if let Some((n, sent)) = s.stall_get_body.take() {
                        let head = Bytes::from(chunk[..n.min(chunk.len())].to_vec());
                        let body =
                            futures_util::stream::once(
                                async move { Ok::<_, std::io::Error>(head) },
                            )
                            .chain(futures_util::stream::once(
                                async move {
                                    sent.notify_one();
                                    std::future::pending::<std::io::Result<Bytes>>().await
                                },
                            ));
                        return (
                            StatusCode::PARTIAL_CONTENT,
                            common,
                            [("content-range", cr)],
                            Body::from_stream(body),
                        )
                            .into_response();
                    }
                    (
                        StatusCode::PARTIAL_CONTENT,
                        common,
                        [("content-range", cr)],
                        chunk,
                    )
                        .into_response()
                }
                None => (StatusCode::OK, common, data).into_response(),
            }
        }
        _ => error(StatusCode::METHOD_NOT_ALLOWED, "MethodNotAllowed"),
    }
}

/// A version is locked for the bucket's days from when it came, or as long as it was extended to.
fn retention(s: &mut FakeState, method: &Method, of: (String, String), body: &[u8]) -> Response {
    let found = s
        .objects
        .get(&of.0)
        .and_then(|l| l.iter().find(|v| v.id == of.1));
    let Some(found) = found else {
        return error(StatusCode::NOT_FOUND, "NoSuchVersion");
    };
    let by_default = found.last_modified + s.lock_days * 86_400;
    let until = s.locks.get(&of).copied().unwrap_or(by_default);
    if method == Method::PUT {
        let text = std::str::from_utf8(body).unwrap();
        let date = text.split("RetainUntilDate>").nth(1).unwrap();
        let to = jkbase_s3::time::from_iso8601(date.trim_end_matches("</")).unwrap();
        if to < until {
            return error(StatusCode::FORBIDDEN, "AccessDenied");
        }
        s.locks.insert(of, to);
        return StatusCode::OK.into_response();
    }
    let until = jkbase_s3::time::to_iso8601(until).unwrap();
    let xml = format!(
        "<Retention><Mode>COMPLIANCE</Mode><RetainUntilDate>{until}</RetainUntilDate></Retention>"
    );
    (StatusCode::OK, xml).into_response()
}

/// One `?versions` page: keys under `prefix` from the markers on (`key-marker` alone: keys
/// after it; with `version-id-marker`: that key's versions after it, then later keys), each
/// key's versions newest first, at most `max-keys` (or the state's `page`) entries.
fn list(s: &FakeState, q: &HashMap<String, String>) -> Response {
    let prefix = q.get("prefix").map(String::as_str).unwrap_or("");
    let marker = q.get("key-marker").cloned().unwrap_or_default();
    let vmarker = q.get("version-id-marker").filter(|v| !v.is_empty());
    let cap = q
        .get("max-keys")
        .and_then(|m| m.parse().ok())
        .unwrap_or(1000usize)
        .min(if s.page == 0 { 1000 } else { s.page });
    let mut entries = Vec::new();
    let mut next = None;
    let from = s.objects.range(prefix.to_string()..);
    'keys: for (key, versions) in from.filter(|(k, _)| !s.unlisted.contains(*k)) {
        if !key.starts_with(prefix) {
            break;
        }
        if !marker.is_empty() && (*key < marker || (*key == marker && vmarker.is_none())) {
            continue;
        }
        let n = versions.len();
        let mut skipping = *key == marker;
        for (i, v) in versions.iter().enumerate().rev() {
            if skipping {
                skipping = Some(&v.id) != vmarker;
                continue;
            }
            if entries.len() == cap {
                next = Some(());
                break 'keys;
            }
            entries.push((key, i + 1 == n, v));
        }
    }
    let mut xml = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListVersionsResult>");
    match (next, entries.last()) {
        (Some(()), Some((key, _, v))) => xml.push_str(&format!(
            "<IsTruncated>true</IsTruncated><NextKeyMarker>{key}</NextKeyMarker>\
             <NextVersionIdMarker>{}</NextVersionIdMarker>",
            v.id
        )),
        _ => xml.push_str("<IsTruncated>false</IsTruncated>"),
    }
    for (key, latest, v) in entries {
        let latest = if latest { "true" } else { "false" };
        let when = jkbase_s3::time::to_iso8601(v.last_modified).unwrap();
        match &v.data {
                Some(d) => xml.push_str(&format!(
                    "<Version><Key>{key}</Key><VersionId>{}</VersionId><IsLatest>{latest}</IsLatest>\
                     <LastModified>{when}</LastModified><Size>{}</Size><StorageClass>{}</StorageClass></Version>",
                    v.id,
                    d.len(),
                    v.class
                )),
                None => xml.push_str(&format!(
                    "<DeleteMarker><Key>{key}</Key><VersionId>{}</VersionId><IsLatest>{latest}</IsLatest>\
                     <LastModified>{when}</LastModified></DeleteMarker>",
                    v.id
                )),
        }
    }
    xml.push_str("</ListVersionsResult>");
    (StatusCode::OK, [("content-type", "application/xml")], xml).into_response()
}
