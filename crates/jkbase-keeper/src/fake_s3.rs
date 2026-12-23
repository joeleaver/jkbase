//! A versioned provider in memory with real Object Lock behaviour, over local HTTP: default
//! locks per bucket, Compliance locks nobody can shorten or delete through, delete markers,
//! lock reads and extensions, its own clock, and faults a test puts in the way.

use axum::body::Bytes;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use jkbase_s3::{S3Client, S3Config};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

#[derive(Clone)]
pub struct Object {
    pub bucket: String,
    pub key: String,
    pub version: String,
    pub body: Vec<u8>,
    pub uploaded: u64,
    pub until: u64,
    pub marker: bool,
}

/// What a fault does to a request.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// 403, which the client doesn't retry.
    Refuse,
    /// Never answered: the test drops the run there, as a crash would.
    Hang,
    /// Done, and answered with an error, as when the answer is lost.
    Lose,
    /// Done, and never answered.
    LoseAndHang,
    /// 302 to a page that answers anything with 200.
    Redirect,
}

/// Sees each request before the provider answers it, and may change what the provider holds.
type Faults = Box<dyn FnMut(&mut State, &Method, &str, &str) -> Option<Fault> + Send>;

#[derive(Default)]
pub struct State {
    pub now: u64,
    /// Seconds each request takes.
    pub pace: u64,
    pub objects: Vec<Object>,
    /// Bucket to its default lock in days.
    pub locks: HashMap<String, u64>,
    pub faults: Option<Faults>,
    /// Every `(key, until - now)` a lock was set to, and every version deleted.
    pub extended: Vec<(String, u64)>,
    pub deleted: Vec<(String, String)>,
    pub page: usize,
    /// A key that is there, and that listings leave out.
    pub unlisted: Option<String>,
    versions: u64,
}

#[derive(Default)]
pub struct Provider {
    state: Mutex<State>,
    pub hung: tokio::sync::Notify,
}

const DAY: u64 = 86_400;

impl Provider {
    pub async fn serve(now: u64) -> (Arc<Self>, String) {
        let p = Arc::<Self>::default();
        {
            let mut s = p.lock();
            s.now = now;
            s.page = 7;
            s.locks = [("nightly".into(), 30), ("hourly".into(), 2)].into();
        }
        let state = p.clone();
        let app = axum::Router::new()
            .fallback(move |method: Method, uri: Uri, body: Bytes| {
                let p = state.clone();
                async move {
                    let fault = {
                        let mut s = p.lock();
                        s.now += s.pace;
                        let q = uri.query().unwrap_or("");
                        let mut f = s.faults.take();
                        let hit = f.as_mut().and_then(|f| f(&mut s, &method, uri.path(), q));
                        s.faults = f;
                        hit
                    };
                    if matches!(fault, Some(Fault::Lose | Fault::LoseAndHang)) {
                        p.lock().answer(method.clone(), uri.clone(), &body);
                    }
                    match fault {
                        Some(Fault::Hang | Fault::LoseAndHang) => {
                            p.hung.notify_one();
                            std::future::pending::<()>().await;
                            unreachable!()
                        }
                        Some(Fault::Redirect) => {
                            let mut r = (StatusCode::FOUND, HeaderMap::new(), vec![]);
                            r.1.insert("location", "/elsewhere/?versions".parse().unwrap());
                            r
                        }
                        Some(Fault::Refuse | Fault::Lose) => {
                            error(StatusCode::FORBIDDEN, "AccessDenied")
                        }
                        None => p.lock().answer(method, uri, &body),
                    }
                }
            })
            .layer(axum::extract::DefaultBodyLimit::disable());
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        (p, format!("http://{addr}"))
    }

    pub fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }
}

type Reply = (StatusCode, HeaderMap, Vec<u8>);

fn error(status: StatusCode, code: &str) -> Reply {
    let xml = format!("<Error><Code>{code}</Code><Message>no</Message></Error>");
    (status, HeaderMap::new(), xml.into_bytes())
}

fn ok(body: impl Into<Vec<u8>>) -> Reply {
    (StatusCode::OK, HeaderMap::new(), body.into())
}

fn iso(t: u64) -> String {
    jkbase_s3::time::to_iso8601(t).unwrap()
}

impl State {
    pub fn has(&self, key: &str, version: &str) -> bool {
        self.get(key, version).is_some()
    }

    pub fn get(&self, key: &str, version: &str) -> Option<&Object> {
        let mut all = self.objects.iter();
        all.find(|o| o.key == key && o.version == version)
    }

    pub fn put(&mut self, bucket: &str, key: &str, body: Vec<u8>, marker: bool) -> String {
        self.versions += 1;
        let version = format!("v{:06}", self.versions);
        self.objects.push(Object {
            bucket: bucket.into(),
            key: key.into(),
            version: version.clone(),
            body,
            uploaded: self.now,
            until: if marker {
                0
            } else {
                self.now + self.locks[bucket] * DAY
            },
            marker,
        });
        version
    }

    fn answer(&mut self, method: Method, uri: Uri, body: &[u8]) -> Reply {
        let path = decode(&uri.path()[1..]);
        let (bucket, key) = path.split_once('/').unwrap();
        let q = query(uri.query().unwrap_or(""));
        let (bucket, key) = (bucket.to_string(), key.to_string());
        if key.is_empty() {
            let mut r = match q.contains_key("object-lock") {
                true => ok(format!(
                    "<ObjectLockConfiguration><ObjectLockEnabled>Enabled</ObjectLockEnabled><Rule>\
                     <DefaultRetention><Mode>COMPLIANCE</Mode><Days>{}</Days></DefaultRetention>\
                     </Rule></ObjectLockConfiguration>",
                    self.locks[&bucket]
                )),
                false => ok(self.listing(&bucket, &q)),
            };
            let date = http_date(self.now).parse().unwrap();
            r.1.insert("date", date);
            return r;
        }
        if method == Method::PUT && !q.contains_key("retention") {
            let v = self.put(&bucket, &key, body.to_vec(), false);
            let mut r = ok("");
            r.1.insert("x-amz-version-id", v.parse().unwrap());
            return r;
        }
        let now = self.now;
        let version = q.get("versionId").cloned().unwrap_or_default();
        let found = self
            .objects
            .iter()
            .position(|o| o.bucket == bucket && o.key == key && o.version == version);
        let Some(i) = found else {
            return error(StatusCode::NOT_FOUND, "NoSuchVersion");
        };
        let o = &mut self.objects[i];
        match (method, q.contains_key("retention")) {
            (Method::GET, true) => ok(format!(
                "<Retention><Mode>COMPLIANCE</Mode><RetainUntilDate>{}</RetainUntilDate></Retention>",
                iso(o.until)
            )),
            (Method::PUT, true) => {
                let text = std::str::from_utf8(body).unwrap();
                let date = text.split("RetainUntilDate>").nth(1).unwrap();
                let date = date.trim_end_matches("</");
                let until = jkbase_s3::time::from_iso8601(date).unwrap();
                if until < o.until {
                    return error(StatusCode::FORBIDDEN, "AccessDenied");
                }
                o.until = until;
                self.extended.push((format!("{bucket}/{key}"), until - now));
                ok("")
            }
            (Method::DELETE, _) => {
                if o.until > now {
                    return error(StatusCode::FORBIDDEN, "AccessDenied");
                }
                self.objects.remove(i);
                self.deleted.push((key, version));
                (StatusCode::NO_CONTENT, HeaderMap::new(), vec![])
            }
            _ => {
                let mut r = ok(o.body.clone());
                r.1.insert("x-amz-version-id", version.parse().unwrap());
                r
            }
        }
    }

    fn listing(&self, bucket: &str, q: &HashMap<String, String>) -> String {
        let prefix = q.get("prefix").map_or("", |p| p);
        let mut all: Vec<&Object> = self
            .objects
            .iter()
            .filter(|o| o.bucket == bucket && o.key.starts_with(prefix))
            .filter(|o| self.unlisted.as_ref() != Some(&o.key))
            .collect();
        // Keys in order, a key's versions newest first.
        all.sort_by(|a, b| a.key.cmp(&b.key).then(b.version.cmp(&a.version)));
        let start = match (q.get("key-marker"), q.get("version-id-marker")) {
            (None, _) => 0,
            (Some(k), None) => all.partition_point(|o| o.key <= *k),
            (Some(k), Some(v)) => {
                all.partition_point(|o| o.key < *k || (o.key == *k && o.version >= *v))
            }
        };
        let rest = &all[start..];
        let shown = &rest[..rest.len().min(self.page)];
        let mut xml = String::from("<ListVersionsResult>");
        match shown.last().filter(|_| rest.len() > shown.len()) {
            Some(l) => xml.push_str(&format!(
                "<IsTruncated>true</IsTruncated><NextKeyMarker>{}</NextKeyMarker>\
                 <NextVersionIdMarker>{}</NextVersionIdMarker>",
                l.key, l.version
            )),
            None => xml.push_str("<IsTruncated>false</IsTruncated>"),
        }
        for o in shown {
            let tag = if o.marker { "DeleteMarker" } else { "Version" };
            xml.push_str(&format!(
                "<{tag}><Key>{}</Key><VersionId>{}</VersionId><IsLatest>false</IsLatest>\
                 <LastModified>{}</LastModified><Size>{}</Size></{tag}>",
                o.key,
                o.version,
                iso(o.uploaded),
                o.body.len()
            ));
        }
        xml.push_str("</ListVersionsResult>");
        xml
    }
}

/// `Thu, 01 Jan 1970 00:00:00 GMT`; the parser ignores a wrong weekday only if it is left out.
fn http_date(t: u64) -> String {
    let iso = iso(t);
    let month = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ][iso[5..7].parse::<usize>().unwrap() - 1];
    format!("{} {month} {} {} GMT", &iso[8..10], &iso[..4], &iso[11..19])
}

fn query(q: &str) -> HashMap<String, String> {
    let pairs = q.split('&').filter(|p| !p.is_empty());
    pairs
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (k.to_string(), decode(v))
        })
        .collect()
}

fn decode(s: &str) -> String {
    let mut out = Vec::new();
    let mut bytes = s.bytes();
    while let Some(b) = bytes.next() {
        out.push(match b {
            b'%' => {
                let hex = [bytes.next().unwrap(), bytes.next().unwrap()];
                u8::from_str_radix(std::str::from_utf8(&hex).unwrap(), 16).unwrap()
            }
            b => b,
        });
    }
    String::from_utf8(out).unwrap()
}

pub fn client(endpoint: &str, bucket: &str) -> S3Client {
    S3Client::new(S3Config {
        endpoint: endpoint.into(),
        region: "r".into(),
        bucket: bucket.into(),
        access_key: "AK".into(),
        secret_key: "SK".into(),
        allow_http: true,
        forbid_host: None,
    })
    .unwrap()
}
