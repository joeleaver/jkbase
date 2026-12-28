use super::super::keeper::tests::{Rig, rig};
use super::super::places::{self, check, check_for};
use super::super::restore_mark::{Mark, put, say_through, stands};
use super::*;
use crate::offsite::restore_disk::mark::FileIs;

pub(in crate::mail_vm) const AT: u64 = 1_790_000_000_000_000;

/// A plane that was `on`, and whose disk is a copy that was put back; the store doesn't know yet.
async fn marked() -> Rig {
    marked_in(rig()).await
}

async fn marked_in(r: Rig) -> Rig {
    r.on().await;
    r.keeper.platform.lock().await.vm_states.clear();
    let mark = Mark {
        restored_at: AT,
        taken_unix: 5,
        record: "r/1".into(),
        file: FileIs::of(&r.disk().metadata().unwrap()).unwrap(),
        before: None,
        fit_before: false,
    };
    put(r.dir.path(), &r.plane(), &mark).unwrap();
    r
}

async fn held() -> Rig {
    held_in(rig()).await
}

/// The disk of `r`, whose mailboxes were just enabled, was put back, and the store knows.
pub(in crate::mail_vm) async fn held_in(r: Rig) -> Rig {
    let r = marked_in(r).await;
    let p = r.plane();
    r.store
        .hold_restored_mail("shop", &p.mbx_id, AT, 5, 9)
        .unwrap();
    r
}

impl Rig {
    fn mark_text(&self) -> String {
        std::fs::read_to_string(places::marker(self.dir.path(), "shop")).unwrap()
    }
    pub(in crate::mail_vm) async fn permit(&self) -> Result<Steps> {
        let all = self.keeper.platform.lock().await.mail_steps.clone();
        all.begin("shop", AT)
    }
}

#[tokio::test]
async fn a_disk_whose_steps_fail_stays_down_and_the_row_says_why() {
    let r = held().await;
    let before = r.plane();
    for _ in 0..3 {
        r.no_pause();
        r.round(true).await;
    }
    // Tried for its steps only, with no mail layer there: an ordinary boot would have changed the state.
    let after = r.plane();
    assert_eq!(
        (after.state, after.state_seq),
        (before.state, before.state_seq)
    );
    let failure = after.restore.unwrap().failure.unwrap();
    assert!(
        failure.times == 3 && failure.why.contains("layer"),
        "{failure:?}"
    );
    assert_ne!(r.vm().await, Some(VmLifecycle::Running));
    let e = check(r.dir.path(), &before).unwrap_err().to_string();
    assert!(e.contains("steps after that are outstanding"), "{e}");
    assert!(
        !r.keeper.tell_hold(&before.mbx_id, Hold::Lasts(AT)),
        "told already"
    );
    assert!(
        r.keeper.tell_hold(&before.mbx_id, Hold::Lasts(AT + 1)),
        "another one"
    );
}

/// Wake, adoption and the wait for its server all ask this.
#[tokio::test]
async fn only_with_the_steps_in_hand_it_may_run() {
    let r = held().await;
    let may = |steps| super::super::may_run_if(true, &r.store, r.dir.path(), "shop", steps);
    assert!(may(None).is_err());
    assert!(may(Some(AT + 1)).is_err(), "another restore's");
    may(Some(AT)).unwrap();
    let steps = r.permit().await.unwrap();
    assert!(r.permit().await.is_err(), "one at a time");
    let all = r.keeper.platform.lock().await.mail_steps.clone();
    assert_eq!(all.of("shop"), Some(AT));
    drop(steps);
    assert_eq!(all.of("shop"), None);
}

#[tokio::test]
async fn one_left_up_by_whoever_did_the_steps_goes_down() {
    let r = held().await;
    let up = async || {
        let mut plat = r.keeper.platform.lock().await;
        plat.vm_states
            .insert("shop.mail".into(), VmLifecycle::Running);
    };
    up().await;
    let steps = r.permit().await.unwrap();
    r.round(true).await;
    assert_eq!(r.vm().await, Some(VmLifecycle::Running), "at its steps");
    drop(steps);
    r.round(true).await;
    assert_ne!(r.vm().await, Some(VmLifecycle::Running));
}

#[tokio::test]
async fn a_store_of_another_time_is_told_of_the_hold() {
    let r = marked().await;
    assert_eq!(r.plane().state, PlaneState::On);
    r.round(true).await;
    let p = r.plane();
    assert!(p.in_restore() && p.state == PlaneState::Starting, "{p:?}");
    assert_eq!(p.restore.unwrap().restored_at, AT);
}

#[tokio::test]
async fn a_lost_mark_or_disk_or_one_that_cant_be_read_boots_nothing() {
    // The mark is lost: the row says it.
    let r = held().await;
    let id = r.plane().mbx_id;
    std::fs::write(places::marker(r.dir.path(), "shop"), &id).unwrap();
    assert!(check(r.dir.path(), &r.plane()).is_err());
    check_for(r.dir.path(), &r.plane(), Some(AT)).expect("the steps can still be done");
    // The disk is.
    let r = held().await;
    std::fs::remove_file(r.disk()).unwrap();
    r.round(true).await;
    let p = r.plane();
    assert_eq!(p.state, PlaneState::Failed);
    assert!(p.failure.as_ref().unwrap().contains("cut short"), "{p:?}");
    r.no_pause();
    r.round(true).await;
    assert_eq!(r.plane(), p, "said once");
    // It had failed for another reason.
    let r = held().await;
    let p = r.plane();
    let p = r.store.step_mailbox_plane(&p, PlaneStep::Failed("no room"));
    assert!(p.unwrap().is_some());
    std::fs::write(places::marker(r.dir.path(), "shop"), format!("{id}\n{{")).unwrap();
    r.no_pause();
    r.round(true).await;
    assert!(r.plane().failure.unwrap().contains("can't be read"));
    // Not even text.
    let r = held().await;
    let bad = [id.as_bytes(), b"\n\xff{"].concat();
    std::fs::write(places::marker(r.dir.path(), "shop"), bad).unwrap();
    r.round(true).await;
    let p = r.plane();
    assert_eq!(p.state, PlaneState::Failed);
    assert!(p.failure.unwrap().contains("can't be read"));
    // It locks in nothing.
    assert_eq!(places::owner(r.dir.path(), "shop").unwrap(), Some(id));
}

/// A read that fails says nothing: what serves goes on, nothing starts, and the next round asks again.
#[tokio::test]
async fn a_read_that_fails_stops_nothing_and_starts_nothing() {
    let r = rig();
    r.on().await;
    let up = async || {
        let mut plat = r.keeper.platform.lock().await;
        plat.vm_states
            .insert("shop.mail".into(), VmLifecycle::Running);
    };
    up().await;
    let (before, mark) = (r.plane(), places::marker(r.dir.path(), "shop"));
    let aside = mark.with_extension("aside");
    let fail = || {
        std::fs::rename(&mark, &aside).unwrap();
        std::fs::create_dir(&mark).unwrap();
    };
    let mend = || {
        std::fs::remove_dir(&mark).unwrap();
        std::fs::rename(&aside, &mark).unwrap();
    };
    fail();
    assert!(
        look(&r.keeper, &before).await.unwrap(),
        "nothing else is done"
    );
    assert_eq!(r.vm().await, Some(VmLifecycle::Running));
    assert_eq!(r.plane(), before);
    assert!(check(r.dir.path(), &before).is_err(), "no start");
    mend();
    assert!(!look(&r.keeper, &before).await.unwrap(), "as ever");
    // The row alone knows of a restore: that one goes down all the same, but not from its steps.
    r.store
        .hold_restored_mail("shop", &before.mbx_id, AT, 5, 9)
        .unwrap();
    fail();
    let steps = r.permit().await.unwrap();
    assert!(look(&r.keeper, &r.plane()).await.unwrap());
    assert_eq!(r.vm().await, Some(VmLifecycle::Running));
    drop(steps);
    assert!(look(&r.keeper, &r.plane()).await.unwrap());
    assert_ne!(r.vm().await, Some(VmLifecycle::Running));
    assert_ne!(r.plane().state, PlaneState::Failed);
}

#[tokio::test]
async fn revoked_it_waits_and_deleted_it_goes() {
    let r = held().await;
    r.store.revoke_mail("shop", "", 2).unwrap();
    r.round(true).await;
    let p = r.plane();
    assert_eq!((p.state, p.reserved_mem_mib), (PlaneState::Revoked, 0));
    assert!(p.in_restore() && r.disk().exists());
    assert!(boot_for_steps(&r.keeper, &p).await.is_err());

    let r = held().await;
    r.store.delete_project("shop").unwrap();
    r.store.delete_mailbox_plane("shop", 2).unwrap();
    r.round(true).await;
    assert!(!r.disk().exists());
    assert!(!places::marker(r.dir.path(), "shop").exists());
}

#[tokio::test]
async fn the_steps_boot_it_and_a_failure_leaves_it_held() {
    let r = held().await;
    let e = boot_for_steps(&r.keeper, &r.plane()).await.err().unwrap();
    // Past the disk's check, up to what the rig lacks.
    assert!(format!("{e:#}").contains("layer"), "{e:#}");
    assert!(r.permit().await.is_ok(), "given back");
    assert!(r.plane().in_restore());
    let r = rig();
    r.on().await;
    let e = boot_for_steps(&r.keeper, &r.plane()).await.err().unwrap();
    assert!(format!("{e:#}").contains("no steps"), "{e:#}");
}

#[tokio::test]
async fn finished_it_is_like_any_other() {
    let r = held().await;
    let steps = r.permit().await.unwrap();
    finish(&r.keeper, &r.plane(), steps).await.unwrap();
    let p = r.plane();
    assert_eq!(p.state, PlaneState::On);
    assert_eq!(r.mark_text(), p.mbx_id);
    check(r.dir.path(), &p).unwrap();
    assert_eq!(stands(r.dir.path(), &p).unwrap(), Stands::No);
}

/// A second restore came between: what was done was done to another disk.
#[tokio::test]
async fn the_steps_of_one_restore_dont_end_another() {
    let r = held().await;
    let steps = r.permit().await.unwrap();
    let p = r.plane();
    r.store
        .hold_restored_mail("shop", &p.mbx_id, AT + 1, 5, 9)
        .unwrap();
    assert!(finish(&r.keeper, &r.plane(), steps).await.is_err());
    assert!(r.plane().in_restore());
}

/// Killed after each write of [`finish`]: the keeper does the rest, and boots nothing before.
#[tokio::test]
async fn an_end_cut_off_is_finished() {
    for row_too in [false, true] {
        let r = held().await;
        say_through(r.dir.path(), &r.plane(), 9).unwrap();
        if row_too {
            r.store.mail_restore_through(&r.plane(), 9).unwrap();
        } else {
            assert!(check(r.dir.path(), &r.plane()).is_err());
        }
        r.round(true).await;
        let p = r.plane();
        assert_eq!(p.state, PlaneState::On, "{row_too}");
        assert_eq!(r.mark_text(), p.mbx_id, "{row_too}");
    }
}
