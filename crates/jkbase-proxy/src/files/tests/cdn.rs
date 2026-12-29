//! The files address as the CDN's origin.

use super::*;

const ORIGIN: &str = "cdn-origin.example.test";

/// Zone 7 is project `app`'s, with the secret `right`; zone 8 is `other`'s, with `others`.
#[derive(Default)]
struct Gate {
    spent: AtomicBool,
    stale: Arc<AtomicBool>,
}

impl CdnOrigin for Gate {
    fn zone(&self, secret: &str) -> Option<CdnZone> {
        let (project, zone_id) = match secret {
            "right" => ("app", 7),
            "others" => ("other", 8),
            _ => return None,
        };
        Some(CdnZone {
            project: project.into(),
            zone_id,
            may_fetch: self.may_fetch(zone_id),
        })
    }

    fn may_fetch(&self, _: u64) -> bool {
        !self.spent.load(Ordering::SeqCst)
    }

    fn fetch(&self, _: &str, _: String) -> Box<dyn CdnFetch> {
        Box::new(Running(self.stale.clone()))
    }
}

struct Running(Arc<AtomicBool>);

impl CdnFetch for Running {
    fn is_stale(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

fn with_cdn() -> (Rig, Arc<Gate>) {
    let mut r = rig();
    let gate = Arc::new(Gate::default());
    let (shelf, served) = (r.shelf.clone(), r.served.clone());
    r.files = r
        .files
        .with_cdn(ORIGIN, gate.clone(), shelf, served)
        .unwrap();
    (r, gate)
}

async fn fetch(r: &Rig, secret: Option<&str>, path: &str) -> Response<ProxyBody> {
    let req = Request::builder().uri(path).header("host", HOST);
    r.files.answer_cdn(secret, &req.body(()).unwrap()).await
}

#[tokio::test]
async fn a_secret_opens_its_projects_public_files_and_nothing_else() {
    let (r, gate) = with_cdn();
    r.shelf.put("a b", &[b"public"]);
    r.shelf.put("p", &[b"private"]);
    r.shelf.close("p");
    for secret in [None, Some(""), Some("wrong"), Some("right ")] {
        assert_refused(&read(fetch(&r, secret, "/b/a%20b").await).await, 403);
    }
    assert_eq!(
        r.shelf.asked.load(Ordering::SeqCst),
        0,
        "nothing was looked up"
    );

    let (status, headers, body) = read(fetch(&r, Some("right"), "/b/a%20b").await).await;
    assert_eq!((status, &body[..]), (200, &b"public"[..]));
    assert_eq!(
        header(&headers, "cache-control"),
        "public, max-age=60, s-maxage=60"
    );
    // Another spelling isn't purged with the file, so it isn't kept.
    let (status, headers, _) = read(fetch(&r, Some("right"), "/b/a%20%62").await).await;
    assert_eq!(status, 200);
    assert_eq!(header(&headers, "cache-control"), "private, no-store");
    // Another project's zone, though `Host` names this one.
    assert_refused(
        &read(fetch(&r, Some("others"), "/b/a%20b").await).await,
        404,
    );
    assert_refused(&read(fetch(&r, Some("right"), "/b/p").await).await, 404);

    // The bytes are the zone's, not the project's.
    assert!(r.files.meter().drain().is_empty());
    assert!(r.files.cdn_meter().unwrap().drain()["7"].1 > 0);

    let before = r.shelf.asked.load(Ordering::SeqCst);
    gate.spent.store(true, Ordering::SeqCst);
    assert_refused(&read(fetch(&r, Some("right"), "/b/a%20b").await).await, 503);
    assert_eq!(
        r.shelf.asked.load(Ordering::SeqCst),
        before,
        "no budget, no lookup"
    );
    gate.spent.store(false, Ordering::SeqCst);

    // Changed while it was fetched: the old bytes don't arrive whole.
    r.shelf.put("big", &[&big()]);
    let mut resp = fetch(&r, Some("right"), "/b/big").await;
    first_chunk(&mut resp).await;
    gate.stale.store(true, Ordering::SeqCst);
    let why = "the file was changed, and what is sent would stay in the CDN";
    assert_broke_off(read(resp).await, why);
}

#[tokio::test]
async fn the_cdns_fetches_are_bounded_and_take_nothing_from_visitors() {
    let (r, _) = with_cdn();
    r.shelf.put("a", &[b"x"]);
    let mut refused = 0;
    // Made-up names: they cost the project's share all the same.
    for i in 0..1600 {
        let resp = fetch(&r, Some("right"), &format!("/b/no-{i}")).await;
        if resp.status() == 503 {
            assert!(resp.headers().contains_key("retry-after"));
            refused += 1;
        }
    }
    assert!(refused > 0, "bounded");
    assert_eq!(r.get("/b/a").await.status(), 200, "a visitor");
    let other = fetch(&r, Some("others"), "/b/a").await;
    assert_eq!(other.status(), 404, "another zone still has its turn");
}
