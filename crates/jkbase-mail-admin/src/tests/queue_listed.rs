//! `crate::queue` with the store that keeps the list: nobody's letter disappears without a word.

use super::queue::{ALICE, BOB, FRIEND, NOW as RESTORED, all, is_parked, vm, waiting};
use crate::fake::queue::letter;
use crate::fake::{Cut, SECRET, Vm};
use crate::*;
use jkbase_control::store::test_support::{mail_sender, mailbox};
use jkbase_control::store::{CancelledLetter, MailboxPlane, Restore, Store};
use std::sync::Arc;

const NOW: u64 = 1_000_000;
const LETTERS: usize = 437;

fn plane(s: &Store) -> MailboxPlane {
    s.mailbox_plane("a").unwrap().unwrap()
}

fn held() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(&dir.path().join("c.redb")).unwrap();
    mail_sender(&s, "a", "t1", "a.example", true, NOW);
    mailbox(&s, "a", "t1", ALICE, NOW);
    let mbx = plane(&s).mbx_id;
    s.hold_restored_mail("a", &mbx, 1, NOW, NOW).unwrap();
    (dir, s)
}

/// As whoever drives the restore has to.
fn row(l: &OutsideLetter) -> CancelledLetter {
    CancelledLetter {
        id: l.id.clone(),
        to: l.to.clone(),
        to_more: 0,
        from: Some(l.from.clone()),
        queued_unix: l.queued_at.and_then(|at| at.timestamp().try_into().ok()),
        cancelled_unix: None,
    }
}

async fn cancel(vm: &'static Vm, s: &Store) -> Result<Cancelled, Error> {
    let list = |letters: Arc<Vec<OutsideLetter>>| {
        let rows: Vec<_> = letters.iter().map(row).collect();
        let listed = s.list_cancelled_mail(&plane(s), &rows, NOW);
        let listed = listed.and_then(|p| p.map(drop).ok_or(anyhow::anyhow!("changed")));
        std::future::ready(listed)
    };
    cancel_outside(&Client::new(vm, SECRET), &all(), RESTORED, list).await
}

fn told(r: &Restore) -> u64 {
    r.cancelled.len() as u64 + r.cancelled_more
}

/// Killed at one call after another, between a list and what is cancelled of it too.
#[tokio::test]
async fn each_letter_cancelled_is_listed_or_counted_and_once() {
    assert_eq!(QUEUE_PORTION, Store::CANCELLED_AT_ONCE);
    let mut kills = 0;
    for how in [Cut::Unsent, Cut::Unheard] {
        for step in [7, 13, 17, 29] {
            let queued = (0..LETTERS).map(|n| match n % 10 {
                0 => letter(&format!("m{n}"), ALICE, &[BOB, FRIEND]),
                _ => letter(&format!("o{n}"), ALICE, &[FRIEND]),
            });
            let (vm, (_d, s)) = (vm(queued.collect()), held());
            // Further on each time, as the first page alone takes 11 calls to read.
            for run in 1.. {
                assert!(run < 100);
                vm.calls.store(0, std::sync::atomic::Ordering::Relaxed);
                *vm.cut.lock().unwrap() = Some((step + 3 * run, how));
                if cancel(vm, &s).await.is_ok() {
                    break;
                }
                kills += 1;
                // Never one that is gone and in neither.
                let parked = |q: &&serde_json::Value| {
                    q["recipients"].get(BOB).is_some() && is_parked(q, FRIEND)
                };
                let state = vm.state.lock().unwrap();
                let untouched = state.queued.len() - state.queued.iter().filter(parked).count();
                let r = plane(&s).restore.unwrap();
                assert!(told(&r) >= (LETTERS - untouched) as u64);
            }
            let r = plane(&s).restore.unwrap();
            assert_eq!(told(&r), LETTERS as u64, "{how:?} {step}");
            assert_eq!(waiting(vm).len(), LETTERS.div_ceil(10));
            let first = &r.cancelled[0];
            assert_eq!(first.from.as_deref(), Some(ALICE));
            assert_eq!(first.queued_unix, Some(1_796_083_200));
        }
    }
    assert!(kills > 40, "{kills}");
}
