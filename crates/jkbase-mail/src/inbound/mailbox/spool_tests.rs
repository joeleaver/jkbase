use super::super::script::{open, spool, taken};
use super::super::store::Fault;
use super::*;
use crate::inbound::spool::InboundSpool;

const KB: u64 = 1024;

/// What one small message costs: a block for the body, one for the row.
const SMALL: u64 = 8 * KB;

/// The host's, the mailbox's, the project's mailboxes', the project's.
type Held = (u64, u64, u64, u64);

fn held(b: &SpoolBudget, project: &str, mailbox: &str) -> Held {
    let t = taken(project, mailbox).mailbox;
    (
        b.total(),
        b.project(&mailbox_key(&t)),
        b.project(&plane_key(&t)),
        b.project(project),
    )
}

#[tokio::test]
async fn what_is_spooled_and_charged_survives_a_restart_in_every_state() {
    let dir = tempfile::tempdir().unwrap();
    let to = [taken("p", "a"), taken("p", "b")];
    let (a, b) = (mailbox_key(&to[0].mailbox), mailbox_key(&to[1].mailbox));
    // After each step, reopened: what is stored, and the ledger from it, are the same.
    let mut before: Option<(Vec<MailboxEnvelope>, [Held; 2])> = None;
    for step in 0..8 {
        let budget = SpoolBudget::new(1 << 30);
        let s = MailboxSpool::open(dir.path(), budget.clone())
            .await
            .unwrap();
        let now = || [held(&budget, "p", "a"), held(&budget, "p", "b")];
        if let Some((all, charged)) = &before {
            assert_eq!(
                (&s.all().await.unwrap(), &now()),
                (all, charged),
                "step {step}"
            );
            if !all.is_empty() {
                assert_eq!(s.read_body("in_01").await.unwrap(), b"hello");
            }
        }
        let want = match step {
            0 => {
                spool(&s, "in_01", &to, b"hello".to_vec(), 5).await.unwrap();
                [(SMALL, SMALL, SMALL, SMALL); 2]
            }
            1 => {
                s.mark_reported("in_01").await.unwrap();
                [(SMALL, SMALL, SMALL, SMALL); 2]
            }
            2 => {
                s.keep_copy("in_01", &a, 9, Some(true)).await.unwrap();
                [(SMALL, SMALL, SMALL, SMALL); 2]
            }
            // Both set aside: out of the project's ceiling, in the mailboxes' own.
            3 => {
                s.keep_copy("in_01", &b, 9, Some(true)).await.unwrap();
                [(SMALL, SMALL, SMALL, 0); 2]
            }
            // No answer says nothing of that.
            4 => {
                s.keep_copy("in_01", &b, 10, None).await.unwrap();
                [(SMALL, SMALL, SMALL, 0); 2]
            }
            5 => {
                s.keep_copy("in_01", &b, 11, Some(false)).await.unwrap();
                [(SMALL, SMALL, SMALL, SMALL); 2]
            }
            6 => {
                s.finish_copy("in_01", &b).await.unwrap();
                s.finish_copy("in_01", &b).await.unwrap();
                [(SMALL, SMALL, SMALL, 0), (SMALL, 0, SMALL, 0)]
            }
            _ => {
                s.finish_copy("in_01", &a).await.unwrap();
                assert!(s.read_body("in_01").await.is_err());
                [(0, 0, 0, 0); 2]
            }
        };
        assert_eq!(now(), want, "step {step}");
        before = Some((s.all().await.unwrap(), now()));
    }
    assert!(before.unwrap().0.is_empty());
}

/// One mailbox's pile stops that mailbox alone; the project's ceiling and the one for all its
/// mailboxes hold too.
#[tokio::test]
async fn each_ceiling_stops_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let budget = SpoolBudget::new(3 << 20);
    let s = MailboxSpool::open(dir.path(), budget.clone())
        .await
        .unwrap();
    let mut n = 0;
    let mut fill = async |to: Taken| {
        let mut taken = 0;
        loop {
            n += 1;
            let (id, body) = (format!("in_{n:04x}"), vec![b'x'; 60 << 10]);
            match spool(&s, &id, std::slice::from_ref(&to), body, 5).await {
                Ok(()) => taken += 1,
                Err(e) => return (taken, e),
            }
        }
    };
    // 64 KiB each with the row: 4 make a quarter of 1 MiB.
    let full = |r: (i32, InboundSpoolError), n: i32, who: &str| {
        assert_eq!(r.0, n, "{who}");
        assert!(
            matches!(&r.1, InboundSpoolError::ProjectFull(p) if p == who),
            "{who}: {:?}",
            r.1
        );
    };
    for m in ["a", "b", "c", "d"] {
        full(fill(taken("p", m)).await, 4, &format!("mbx-p|{m}"));
    }
    full(fill(taken("p", "e")).await, 0, "p");
    for e in s.all().await.unwrap() {
        let m = mailbox_key(&e.copies[0].mailbox);
        s.keep_copy(&e.in_id, &m, 9, Some(true)).await.unwrap();
    }
    assert_eq!(budget.project("p"), 0);
    full(fill(taken("p", "a")).await, 0, "mbx-p|a");
    for m in ["e", "f", "g"] {
        full(fill(taken("p", m)).await, 4, &format!("mbx-p|{m}"));
    }
    // The last fills its own and the one for them all, which is named first.
    full(fill(taken("p", "h")).await, 4, "mbx-p|");
    for e in s.all().await.unwrap() {
        let m = mailbox_key(&e.copies[0].mailbox);
        s.keep_copy(&e.in_id, &m, 9, Some(true)).await.unwrap();
    }
    full(fill(taken("p", "i")).await, 0, "mbx-p|");
    // Another project's mail still comes in, up to the host's ceiling.
    let mut other = taken("q", "a");
    (other.queued_bytes_max, other.mailbox_queued_bytes_max) = (1 << 30, 1 << 30);
    let r = fill(other).await;
    assert_eq!(r.0, 16);
    assert!(matches!(r.1, InboundSpoolError::HostFull));
}

#[tokio::test]
async fn a_failed_write_leaves_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let budget = SpoolBudget::new(1 << 30);
    let s = MailboxSpool::open(dir.path(), budget.clone())
        .await
        .unwrap();
    std::fs::remove_dir(dir.path().join("bodies")).unwrap();
    let to = [taken("p", "a")];
    let r = spool(&s, "in_01", &to, vec![1], 5).await;
    assert!(matches!(r, Err(InboundSpoolError::Io(_))));
    assert_eq!(held(&budget, "p", "a"), (0, 0, 0, 0));
    assert!(s.all().await.unwrap().is_empty() && s.take_fresh().is_empty());
    std::fs::create_dir(dir.path().join("bodies")).unwrap();
    spool(&s, "in_01", &to, vec![1], 5).await.unwrap();
}

/// redb takes nothing after a failed write. Whether that write is on disk or not, once the store is
/// opened again a message that got no `250` is gone, any other is as its row says, and so is the
/// ledger.
#[tokio::test]
async fn a_failed_write_is_settled_once_the_store_is_open_again() {
    for (fault, landed) in [(Fault::NextIsLost, false), (Fault::NextLands, true)] {
        let dir = tempfile::tempdir().unwrap();
        let budget = SpoolBudget::new(1 << 30);
        let s = MailboxSpool::open(dir.path(), budget.clone())
            .await
            .unwrap();
        let to = [taken("p", "a")];
        let a = mailbox_key(&to[0].mailbox);
        let fail = || *s.store.fault.lock().unwrap() = fault;
        let stopped = async || {
            assert!(!s.takes_mail());
            assert!(spool(&s, "in_0f", &to, vec![1], 5).await.is_err());
            assert!(s.finish_copy("in_01", &a).await.is_err());
            *s.store.fault.lock().unwrap() = Fault::DiskFull;
            s.recover().await;
            assert!(!s.takes_mail());
            *s.store.fault.lock().unwrap() = Fault::Latched;
            s.recover().await;
            assert!(s.takes_mail());
        };
        spool(&s, "in_01", &to, vec![1], 5).await.unwrap();

        fail();
        assert!(spool(&s, "in_02", &to, vec![2], 5).await.is_err());
        stopped().await;
        assert!(s.read_body("in_02").await.is_err());
        assert_eq!(s.all().await.unwrap().len(), 1);
        assert_eq!(held(&budget, "p", "a"), (SMALL, SMALL, SMALL, SMALL));

        fail();
        assert!(s.keep_copy("in_01", &a, 9, Some(true)).await.is_err());
        stopped().await;
        let aside = s.get("in_01").await.unwrap().unwrap().copies[0].set_aside;
        assert_eq!(aside, landed);
        let project = if landed { 0 } else { SMALL };
        assert_eq!(held(&budget, "p", "a"), (SMALL, SMALL, SMALL, project));

        fail();
        assert!(s.finish_copy("in_01", &a).await.is_err());
        assert!(s.read_body("in_01").await.is_ok(), "until it's sure");
        stopped().await;
        assert_eq!(s.read_body("in_01").await.is_err(), landed);
        s.finish_copy("in_01", &a).await.unwrap();
        assert_eq!(held(&budget, "p", "a"), (0, 0, 0, 0));
        assert!(s.all().await.unwrap().is_empty() && s.read_body("in_01").await.is_err());
    }
}

#[tokio::test]
async fn a_restart_removes_only_bodies_without_a_row() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path()).await;
    let bad = Write::Put {
        table: ENVELOPES.into(),
        key: Bytes::from("in_0b"),
        value: Bytes::from("a newer build's"),
    };
    s.store.transact(vec![], bad).await.unwrap();
    spool(&s, "in_0a", &[taken("p", "a")], vec![1], 5)
        .await
        .unwrap();
    drop(s);
    for f in ["in_0b", "in_0c", ".tmp-in_0d"] {
        std::fs::write(dir.path().join("bodies").join(f), b"x").unwrap();
    }
    let s = open(dir.path()).await;
    let kept = std::fs::read_dir(dir.path().join("bodies")).unwrap();
    let mut kept: Vec<_> = kept.map(|e| e.unwrap().file_name()).collect();
    kept.sort();
    assert_eq!(kept, ["in_0a", "in_0b"]);
    assert_eq!(s.all().await.unwrap().len(), 1);
}

/// What an older edge does with the directory it shares: nothing.
#[tokio::test]
async fn the_apps_spool_leaves_it_alone() {
    let dir = tempfile::tempdir().unwrap();
    let ours = dir.path().join("mailbox");
    let s = open(&ours).await;
    spool(&s, "in_0a", &[taken("p", "a")], vec![1], 5)
        .await
        .unwrap();
    drop(s);
    let apps = InboundSpool::open(dir.path(), SpoolBudget::unlimited())
        .await
        .unwrap();
    assert!(apps.all().await.unwrap().is_empty());
    let s = open(&ours).await;
    assert_eq!(s.all().await.unwrap().len(), 1);
    assert_eq!(s.read_body("in_0a").await.unwrap(), [1]);
}
