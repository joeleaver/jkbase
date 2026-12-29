//! What an answer's body holds: one chunk at a time, and its permit until the last one is sent.

use super::Hosting;
use crate::edge::body::metered;
use crate::edge::disk::TenantFile;
use crate::edge::resolve::AnswerBody;
use crate::edge::room::MIN_CHUNK;
use crate::edge::{EdgeConfig, EdgeMode, ReadLimitsConfig, StaticEdge};
use http_body_util::BodyExt;
use std::sync::Arc;
use std::task::Poll;

#[tokio::test]
async fn a_chunk_is_read_once_the_one_before_is_sent() {
    let h = Hosting::new("body-chunks");
    let limits = ReadLimitsConfig {
        max_bodies: 1,
        chunk_memory: 0,
        ..ReadLimitsConfig::default()
    };
    let config = EdgeConfig {
        hosting_dir: h.dir.clone(),
        mode: EdgeMode::Serve,
        serve_projects: Default::default(),
        switch: Default::default(),
        sample_one_in: 0,
        max_compares: 1,
        limits,
    };
    let edge = StaticEdge::new(config, Default::default()).unwrap().inner;
    let len = MIN_CHUNK + 10;
    std::fs::write(h.dir.join("f"), vec![7u8; len]).unwrap();
    let file = TenantFile::new(std::fs::File::open(h.dir.join("f")).unwrap());
    let answer = AnswerBody::File {
        file,
        start: 0,
        len: len as u64,
    };
    let project = edge.limits.project("p");
    let permit = edge.limits.try_body(&project).unwrap();
    let lifetime = edge.served.lifetime("p");
    let mut body = metered(&edge, answer, &Arc::from("p"), lifetime, &project, permit, None);

    let first = body.frame().await.unwrap().unwrap().into_data().unwrap();
    assert_eq!(first.len(), MIN_CHUNK, "no memory for more");
    let mut next = Box::pin(body.frame());
    assert!(
        std::future::poll_fn(|cx| Poll::Ready(next.as_mut().poll(cx).is_pending())).await,
        "the first isn't sent"
    );
    drop(first);
    let last = next.await.unwrap().unwrap().into_data().unwrap();
    assert_eq!(last.len(), 10);

    // The server is done with the body, but the visitor hasn't taken the last chunk.
    drop(body);
    assert_eq!(edge.limits.bodies_free(), 0);
    drop(last);
    assert_eq!(edge.limits.bodies_free(), 1);
}
