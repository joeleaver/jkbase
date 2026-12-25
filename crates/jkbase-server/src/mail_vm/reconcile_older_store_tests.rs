//! The control store put back from an older copy, which knows less than the VMs do; and what a run
//! goes by when it decides that a mailbox's time is up.

use super::*;
use jkbase_control::store::test_support::drop_mail_secret;

const JO: &str = "jo@shop.example";

impl Rig {
    fn delete_jo(&self, now: u64) {
        let done = self.store.delete_mailbox("shop", by("t1"), JO, now);
        done.unwrap().unwrap();
    }

    fn restore_jo(&self, now: u64) {
        let done = self.store.restore_mailbox("shop", by("t1"), JO, now);
        done.unwrap().unwrap();
    }

    /// A copy of the store as it is now.
    fn copy(&self) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::copy(self.dir.path().join("s.redb"), dir.path().join("s.redb")).unwrap();
        dir
    }

    /// The host with `copy` for its store, and the VMs as they are.
    async fn put_back(self, copy: tempfile::TempDir) -> Rig {
        let store = Store::open(&copy.path().join("s.redb")).unwrap();
        let platform = PlatformState::for_test(copy.path(), store.clone());
        rig_on(
            copy,
            store,
            Arc::new(Mutex::new(platform)),
            (self.shop, self.blog),
        )
        .await
    }

    /// Rounds until nothing is left to do now, or it is only tried again.
    async fn settle(&self) {
        for _ in 0..3 {
            tokio::time::advance(RETRY_MOST).await;
            self.round(&self.vms()).await;
        }
    }

    /// The account the mail is in.
    fn account(&self) -> Option<String> {
        let state = self.shop.state.lock().unwrap();
        let mut all = state.accounts.iter();
        let jo = all.find(|(_, a)| a["name"] == "jo")?;
        Some(jo.0.clone())
    }

    /// Its time is up by the store, and the mail is there all the same.
    async fn is_kept(&self, account: &Option<String>) {
        let due = self.row("shop", "jo").purge_unix().unwrap();
        self.clock.store(due + 1, Ordering::Relaxed);
        self.settle().await;
        assert_eq!(self.account(), *account);
        assert_eq!(self.row("shop", "jo").state, MailboxState::Deleted);
    }
}

/// Alone on its domain, it keeps the role addresses when it is deleted, and they move when another
/// mailbox comes: the row is changed, and pending, for a reason that isn't its deletion.
#[tokio::test(start_paused = true)]
async fn an_undeleted_mailbox_outlives_an_older_store_and_a_neighbour() {
    // The copy is from after the VM confirmed the deletion, or from before.
    for confirmed in [true, false] {
        let r = rig().await;
        r.add("shop", "jo");
        r.settle().await;
        let account = r.account();
        assert!(account.is_some());
        let now = unix_now();
        r.delete_jo(now);
        let mut copy = r.copy();
        r.settle().await;
        assert!(!r.row("shop", "jo").pending());
        if confirmed {
            copy = r.copy();
        }
        r.restore_jo(now + 60);
        r.settle().await;

        let r = r.put_back(copy).await;
        assert_eq!(r.row("shop", "jo").pending(), !confirmed);
        r.settle().await;
        let before = r.row("shop", "jo");
        assert!(before.aliases.contains(&"postmaster@shop.example".into()));
        r.add("shop", "mo");
        let after = r.row("shop", "jo");
        assert!(after.aliases.is_empty() && after.pending());
        r.settle().await;
        r.is_kept(&account).await;
    }
}

/// Deleted, confirmed, undone: nothing else happens but that the older store is back and time goes by.
#[tokio::test(start_paused = true)]
async fn a_confirmed_deletion_that_was_undone_is_never_over() {
    let r = rig().await;
    r.add("shop", "jo");
    r.settle().await;
    let account = r.account();
    let now = unix_now();
    r.delete_jo(now);
    r.settle().await;
    let copy = r.copy();
    r.restore_jo(now + 60);
    r.settle().await;
    let r = r.put_back(copy).await;
    r.is_kept(&account).await;
}

/// The way out: undelete it in the older store too. Deleted again after that, it goes when due.
#[tokio::test(start_paused = true)]
async fn after_an_older_store_a_new_deletion_counts() {
    let r = rig().await;
    let jo = r.add("shop", "jo");
    r.settle().await;
    let now = unix_now();
    r.delete_jo(now);
    let copy = r.copy();
    r.settle().await;
    r.restore_jo(now + 60);
    r.settle().await;
    let r = r.put_back(copy).await;
    r.settle().await;
    r.restore_jo(now + 90);
    r.settle().await;
    assert!(!r.row("shop", "jo").pending());
    r.delete_jo(now + 120);
    r.settle().await;
    assert!(!r.row("shop", "jo").pending() && r.account().is_some());
    let due = r.row("shop", "jo").purge_unix().unwrap();
    r.clock.store(due, Ordering::Relaxed);
    r.settle().await;
    assert_eq!(r.account(), None);
    let mbx_id = r.plane("shop").mbx_id;
    let purged = r.store.purged_deletion(&mbx_id, &jo.id).unwrap();
    assert_eq!(purged, Some(now + 120));
}

/// A run reads the time before the rows: a mailbox that comes back in its last second isn't due,
/// though the second is over when the run goes on.
#[tokio::test(start_paused = true)]
async fn one_that_comes_back_in_its_last_second_stays() {
    let r = rig().await;
    r.add("shop", "jo");
    r.settle().await;
    r.delete_jo(unix_now());
    r.settle().await;
    let account = r.account();
    let due = r.row("shop", "jo").purge_unix().unwrap();
    let store = r.store.clone();
    // Between the two reads.
    let platform = r.platform.clone();
    let (sessions, wake) = (r.reconciler.sessions.clone(), r.reconciler.wake.clone());
    let reconciler = Reconciler::with_clock(platform, r.store.clone(), sessions, wake, move || {
        let back = store.restore_mailbox("shop", by("t1"), JO, due - 1);
        back.unwrap().unwrap();
        due
    });
    // The only run, or the other's look at the clock would come first.
    r.platform.lock().await.vm_states.remove("blog.mail");
    let r = Rig { reconciler, ..r };
    assert_eq!(r.round(&r.vms()).await, 1);
    assert!(!r.row("shop", "jo").pending());
    assert_eq!(r.account(), account);
    assert_eq!(r.row("shop", "jo").state, MailboxState::Active);
}

/// Nothing is asked of a VM whose secret can't be read, and it isn't tried every three seconds.
#[tokio::test(start_paused = true)]
async fn without_the_secret_it_is_paced_too() {
    let r = rig().await;
    r.add("shop", "jo");
    r.platform.lock().await.vm_states.remove("blog.mail");
    drop_mail_secret(&r.store, "shop");
    let nobody = At(|ip| async move { panic!("asked {ip}") });
    let mut pauses = Vec::new();
    for _ in 0..4 {
        assert_eq!(r.round(&nobody).await, 1);
        let ended = Instant::now();
        while {
            tokio::time::advance(EVERY).await;
            let notes = r.reconciler.notes.lock().unwrap();
            Instant::now() < notes.last[&r.plane("shop").mbx_id].next
        } {
            assert_eq!(r.round(&nobody).await, 0);
        }
        pauses.push(ended.elapsed().as_secs());
    }
    assert_eq!(pauses, [30, 60, 120, 240]);
}

#[test]
fn the_operator_is_told_once_whatever_turns_a_vm_takes() {
    let mut last = Last {
        state_seq: 1,
        incarnation: 1,
        revisions: Vec::new(),
        failures: 0,
        next: Instant::now(),
        at: Instant::now(),
        told: Vec::new(),
    };
    let mut news = |says: &[&str]| last.news(says.iter().map(|s| s.to_string()).collect());
    assert_eq!(news(&["a"]), ["a"]);
    assert_eq!(news(&["b", "a"]), ["b"]);
    for _ in 0..3 {
        assert!(news(&["a"]).is_empty() && news(&["b"]).is_empty());
    }
    // All was well in between: then it is news.
    assert!(news(&[]).is_empty());
    assert_eq!(news(&["a"]), ["a"]);
    // One that always has something new to say can't fill the memory.
    for n in 0..5 * TOLD_MOST {
        news(&[&n.to_string()]);
    }
    assert!(last.told.len() <= TOLD_MOST + 1);
}
