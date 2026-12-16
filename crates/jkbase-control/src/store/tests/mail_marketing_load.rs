//! M2b under load from one tenant: the public pages' GETs never take the store's writer, and
//! confirmation leases are shared fairly across projects.

use super::mail_marketing::*;
use super::mail_send::*;
use super::*;
use jkbase_common::mail_marketing::{ConfirmView, LookupResponse};
use std::sync::mpsc;
use std::time::Duration;

/// Run `f` on another thread while this one holds the store's write transaction: `Some` if it
/// answered without waiting for the writer.
fn answers_while_writer_held<T: Send + 'static>(
    store: &Store,
    f: impl FnOnce(Store) -> T + Send + 'static,
) -> Option<T> {
    let held = store.db.begin_write().unwrap();
    let (tx, rx) = mpsc::channel();
    let s = store.clone();
    let worker = std::thread::spawn(move || {
        let _ = tx.send(f(s));
    });
    let got = rx.recv_timeout(Duration::from_secs(2)).ok();
    drop(held);
    worker.join().unwrap();
    got
}

/// M2b review: a valid `/u` or `/c` link fetched in a loop opened (and dropped) a write
/// transaction per GET, queuing every send and report behind the tenant's reloads.
#[test]
fn the_pages_gets_read_without_the_writer() {
    let (store, path) = tmp_db();
    let a = mk_sender(&store, "a", "t1", "a.example.com");
    let tok = mail_from(&store, &a, "news@a.example.com", "u@d.example", "news", NOW);
    unsub(&store, &tok, false, NOW);
    store
        .queue_resub_request("a", "u@d.example", NOW + 1)
        .unwrap();
    let c = send_confirms(&store, NOW + 2)
        .pop()
        .expect("a confirmation");
    let link = confirm_token(&c);

    let t = tok.clone();
    let looked = answers_while_writer_held(&store, move |s| s.lookup_unsub_token(&t).unwrap());
    assert!(
        matches!(looked, Some(LookupResponse::Found { .. })),
        "the unsubscribe page waited for the writer"
    );
    let viewed =
        answers_while_writer_held(&store, move |s| s.confirm_view(&link, NOW + 3).unwrap());
    assert!(
        matches!(viewed, Some(ConfirmView::Valid { .. })),
        "the confirmation page waited for the writer"
    );
    let _ = std::fs::remove_file(&path);
}

/// Unsubscribe `n` addresses of project `p` (From `from`) and queue each for a confirmation.
fn queue(store: &Store, secret: &str, p: &str, from: &str, n: usize) {
    for i in 0..n {
        let to = format!("u{i}@{p}.example.net");
        let tok = mail_from(store, secret, from, &to, "news", NOW);
        unsub(store, &tok, false, NOW);
        store.queue_resub_request(p, &to, NOW + 1).unwrap();
    }
}

fn lease_n(store: &Store, max: usize, now: u64) -> Vec<String> {
    store
        .lease_confirmations(
            max,
            &ConfirmCtx {
                now,
                mail_suffix: SUFFIX,
                web_host: WEB_HOST,
            },
        )
        .unwrap()
        .into_iter()
        .map(|c| c.to.rsplit('@').next().unwrap().to_string())
        .collect()
}

/// M2b review: leases walked projects in `mail_id` order and the edge leases again while a lease
/// comes back full, so the first project with a large cap took every lease and starved the rest.
#[test]
fn confirmation_leases_are_shared_across_projects() {
    let (store, path) = tmp_db();
    let a = mk_sender(&store, "a", "t1", "a.example.com");
    let b = mk_sender(&store, "b", "t2", "b.example.com");
    // The busy project is the one first in mail_id order, the order leases used to walk.
    let (busy, quiet) = if mail_id(&store, "a") < mail_id(&store, "b") {
        (
            ("a", &a, "news@a.example.com"),
            ("b", &b, "news@b.example.com"),
        )
    } else {
        (
            ("b", &b, "news@b.example.com"),
            ("a", &a, "news@a.example.com"),
        )
    };
    queue(&store, busy.1, busy.0, busy.2, 8);
    queue(&store, quiet.1, quiet.0, quiet.2, 1);
    let got = lease_n(&store, 4, NOW + 2);
    assert_eq!(got.len(), 4, "the share left over goes to the busy project");
    let quiet_host = format!("{}.example.net", quiet.0);
    assert!(
        got.contains(&quiet_host),
        "the quiet project starved: {got:?}"
    );
    let _ = std::fs::remove_file(&path);
}

/// With more projects than lease slots, successive leases rotate: least recently served first.
#[test]
fn leases_rotate_when_projects_outnumber_slots() {
    let (store, path) = tmp_db();
    let mut hosts = Vec::new();
    for (p, t) in [("a", "t1"), ("b", "t2"), ("c", "t3")] {
        let host = format!("{p}.example.com");
        let s = mk_sender(&store, p, t, &host);
        queue(&store, &s, p, &format!("news@{host}"), 2);
        hosts.push(format!("{p}.example.net"));
    }
    let mut served: Vec<String> = (0..3).flat_map(|_| lease_n(&store, 1, NOW + 2)).collect();
    served.sort();
    assert_eq!(
        served, hosts,
        "each project served once in three single-slot leases"
    );
    let _ = std::fs::remove_file(&path);
}
