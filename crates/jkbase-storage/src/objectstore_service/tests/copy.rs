//! Server-side copies at the front: whose source, whose signature, and what they reserve.

use super::slow_tier::rig;
use super::*;

pub(super) const FROM: &str = "x-amz-copy-source";

/// PUT `path` as a copy, `signed` headers in the signature and `unsigned` ones added after.
pub(super) fn copy(
    path: &str,
    signed: &[(&str, &str)],
    unsigned: &[(&str, &str)],
    (akid, secret): (&str, &str),
) -> Request {
    let (auth, amzd) = sigv4::sign_header_with(
        "PUT",
        "storage.test",
        path,
        &[],
        "UNSIGNED-PAYLOAD",
        signed,
        akid,
        secret,
        "us-east-1",
        now_secs(),
    );
    // No Content-Length: a copy has nothing to declare.
    let mut b = HttpRequest::put(path)
        .header("host", "storage.test")
        .header("authorization", auth)
        .header("x-amz-date", amzd)
        .header("x-amz-content-sha256", "UNSIGNED-PAYLOAD");
    for (k, v) in signed.iter().chain(unsigned) {
        b = b.header(*k, *v);
    }
    b.body(Body::empty()).unwrap()
}

#[tokio::test]
async fn a_copy_is_signed_and_of_the_projects_own() {
    let rig = rig("copy-own", 0, 0).await;
    let me = (rig.akid.as_str(), rig.secret.as_str());
    rig.put("/bkt/a", "mine", None).await;
    let from = [(FROM, "/bkt/a")];
    let (st, xml) = rig.send(copy("/bkt/b", &from, &[], me)).await;
    assert_eq!(st, StatusCode::OK, "{xml}");
    let get = signed("GET", "/bkt/b", me.0, me.1, "");
    assert_eq!(rig.send(get).await, (StatusCode::OK, "mine".into()));

    // Another tenant's key, in a bucket of the same name: it finds its own objects or none.
    mk_project(&rig.svc.control, "theirs", "tenant-y");
    let k = rig
        .svc
        .control
        .create_access_key("theirs", "tenant-y", "")
        .unwrap();
    let them = (k.access_key_id.as_str(), k.secret_key.as_str());
    rig.send(signed("PUT", "/bkt", them.0, them.1, "")).await;
    for source in ["/bkt/a", "/proj/bkt/a", "/../proj/bkt/a", "/bkt/../bkt/a"] {
        let (st, xml) = rig
            .send(copy("/bkt/got", &[(FROM, source)], &[], them))
            .await;
        assert!(st.is_client_error(), "{source}: {st} {xml}");
    }

    // Who was given a link to upload one object can't make it read another.
    let url = sigv4::presign(
        "PUT",
        "storage.test",
        "/bkt/up",
        me.0,
        me.1,
        "us-east-1",
        900,
        now_secs(),
    );
    let link = HttpRequest::put(url.split_once("storage.test").unwrap().1)
        .header("host", "storage.test")
        .header(FROM, "/bkt/a")
        .body(Body::empty())
        .unwrap();
    for req in [link, copy("/bkt/up", &[], &from, me)] {
        let (st, xml) = rig.send(req).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{xml}");
        assert!(xml.contains("must be signed"), "{xml}");
    }
    let get = signed("GET", "/bkt/up", me.0, me.1, "");
    assert_eq!(rig.send(get).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_copy_reserves_its_sources_size() {
    let rig = rig("copy-quota", 0, 0).await;
    let me = (rig.akid.as_str(), rig.secret.as_str());
    rig.put("/bkt/a", &"x".repeat(1_000_000), None).await;
    let entry = rig.svc.project_entry("proj").await.unwrap();
    // As if just walked, so that no walk comes in between.
    let reserved = || {
        let mut u = entry.usage.lock().unwrap();
        u.sampled_at = Instant::now();
        (u.reserved_bytes, u.reserved_objects)
    };
    let before = reserved();
    let from = [(FROM, "/bkt/a")];
    let (st, xml) = rig.send(copy("/bkt/b", &from, &[], me)).await;
    assert_eq!(st, StatusCode::OK, "{xml}");
    let after = reserved();
    assert_eq!(after, (before.0 + 1_000_000, before.1 + 1));

    // Over the cap: refused. Failed: given back.
    let mut q = DEFAULT_QUOTA;
    q.storage_bytes_max = 2_500_000;
    rig.svc.control.set_quota("proj", &q).unwrap();
    rig.svc.invalidate_usage_sample(&entry);
    let (st, xml) = rig.send(copy("/bkt/c", &from, &[], me)).await;
    assert_eq!(st, StatusCode::INSUFFICIENT_STORAGE, "{xml}");
    rig.svc.control.set_quota("proj", &DEFAULT_QUOTA).unwrap();
    let before = reserved();
    for file in files(&rig.dir.join("data")) {
        if file.metadata().unwrap().len() == 1_000_000 {
            std::fs::write(file, "cut short").unwrap();
        }
    }
    let (st, _) = rig.send(copy("/bkt/c", &from, &[], me)).await;
    assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reserved(), before);
}

fn files(dir: &std::path::Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path());
    entries
        .flat_map(|p| if p.is_dir() { files(&p) } else { vec![p] })
        .collect()
}
