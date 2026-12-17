use super::*;

fn req<'a>(target: &'a str, object: &'a str) -> RemoteDeleteRequest<'a> {
    RemoteDeleteRequest {
        target,
        object,
        bytes: 10,
        project_id: "p",
        tenant_id: Some("t"),
    }
}

#[test]
fn enqueue_is_one_idempotent_batch() {
    let (store, _p) = tmp_db();
    let objs: Vec<String> = (0..5000).map(|i| format!("seg-{i:05}")).collect();
    let batch: Vec<_> = objs.iter().map(|o| req("ovh-va", o)).collect();
    assert_eq!(store.enqueue_remote_deletes(&batch, 100).unwrap(), 5000);
    assert_eq!(
        store.enqueue_remote_deletes(&batch, 200).unwrap(),
        0,
        "re-enqueue is a no-op"
    );
    assert_eq!(
        store.remote_delete_pending("ovh-va").unwrap(),
        (5000, 50_000)
    );
    assert_eq!(store.remote_delete_pending("other").unwrap(), (0, 0));
    // One bad entry refuses the whole batch.
    let bad = [req("ovh-va", "new-1"), req("ovh-va", "bad\0")];
    assert!(store.enqueue_remote_deletes(&bad, 100).is_err());
    assert_eq!(store.remote_delete_pending("ovh-va").unwrap().0, 5000);
    assert!(store.enqueue_remote_deletes(&[req("", "x")], 1).is_err());
}

#[test]
fn claim_leases_done_removes_and_failures_back_off() {
    let (store, _p) = tmp_db();
    store
        .enqueue_remote_deletes(
            &[
                req("va", "a"),
                req("va", "b"),
                req("va", "c"),
                req("or", "a"),
            ],
            100,
        )
        .unwrap();
    // Not due before its enqueue time.
    assert!(
        store
            .claim_remote_deletes("va", 99, 10, 60)
            .unwrap()
            .is_empty()
    );
    let got = store.claim_remote_deletes("va", 100, 2, 60).unwrap();
    assert_eq!(
        got.iter().map(|e| e.object.as_str()).collect::<Vec<_>>(),
        vec!["a", "b"]
    );
    assert_eq!(got[0].project_id, "p");
    assert_eq!(got[0].tenant_id.as_deref(), Some("t"));
    assert_eq!(got[0].enqueued_at, 100);
    // Leased: a second claim gets only c; the other target is separate.
    let got = store.claim_remote_deletes("va", 101, 10, 60).unwrap();
    assert_eq!(
        got.iter().map(|e| e.object.as_str()).collect::<Vec<_>>(),
        vec!["c"]
    );
    assert_eq!(
        store.claim_remote_deletes("or", 101, 10, 60).unwrap().len(),
        1
    );

    assert!(store.remote_delete_done("va", "a").unwrap());
    assert!(
        !store.remote_delete_done("va", "a").unwrap(),
        "already gone"
    );
    let failed = store
        .remote_delete_failed("va", "b", 110, "503 from provider")
        .unwrap()
        .unwrap();
    assert_eq!(failed.attempts, 1);
    assert_eq!(failed.due, 110 + remote_delete_backoff(1));
    assert_eq!(failed.last_error.as_deref(), Some("503 from provider"));
    assert!(
        store
            .remote_delete_failed("va", "zzz", 110, "x")
            .unwrap()
            .is_none()
    );

    // A dead drainer's lease (c, until 161) runs out and c falls due again; b waits its backoff.
    let got = store.claim_remote_deletes("va", 161, 10, 60).unwrap();
    assert_eq!(
        got.iter().map(|e| e.object.as_str()).collect::<Vec<_>>(),
        vec!["c"]
    );
    let got = store
        .claim_remote_deletes("va", 110 + remote_delete_backoff(1), 10, 60)
        .unwrap();
    assert_eq!(
        got.iter().map(|e| e.object.as_str()).collect::<Vec<_>>(),
        vec!["b"]
    );
    assert_eq!(got[0].attempts, 1, "attempts survive a claim");
    assert_eq!(store.remote_delete_pending("va").unwrap().0, 2);
}

#[test]
fn backoff_doubles_to_a_cap_and_never_gives_up() {
    assert_eq!(remote_delete_backoff(1), REMOTE_DELETE_BASE_BACKOFF_SECS);
    assert_eq!(
        remote_delete_backoff(2),
        2 * REMOTE_DELETE_BASE_BACKOFF_SECS
    );
    assert_eq!(remote_delete_backoff(1000), REMOTE_DELETE_MAX_BACKOFF_SECS);
    let (store, _p) = tmp_db();
    store.enqueue_remote_deletes(&[req("va", "a")], 0).unwrap();
    for i in 0..40 {
        store
            .remote_delete_failed("va", "a", i, "down")
            .unwrap()
            .unwrap();
    }
    assert_eq!(
        store.remote_delete_pending("va").unwrap().0,
        1,
        "still queued"
    );
}
