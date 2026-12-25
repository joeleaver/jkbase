//! What shuts a project's mail and opens it again, a mailbox that was refused and is well again, and
//! a copy whose message was lost.

use super::*;

const DAY: u64 = 24 * 3600;
const MIN5: u64 = PROBE_EVERY_SECS;

fn plane(s: &Store) -> MailboxPlane {
    s.mailbox_plane("a").unwrap().unwrap()
}

/// The plane as a VM that is up has it.
fn on(s: &Store) -> MailboxPlane {
    let recorded = s.record_mail_vm(&plane(s)).unwrap().plane;
    s.step_mailbox_plane(&recorded, PlaneStep::On).unwrap();
    plane(s)
}

fn probe(s: &Store, went: Probed, now: u64) -> Gate {
    s.note_probe(&plane(s), went, now).unwrap()
}

fn what(s: &Store) -> Vec<String> {
    let all = s.mailbox_changes("a", 100).unwrap();
    all.into_iter().map(|e| e.what).collect()
}

/// Silence for an hour, from `from`. Returns when it was over.
fn an_hour(s: &Store, from: u64) -> u64 {
    for n in 0..SHUT_AFTER_SECS / MIN5 {
        assert_eq!(probe(s, Probed::Silent, from + n * MIN5), Gate::AsBefore);
        assert!(takes(s), "{n}");
    }
    from + SHUT_AFTER_SECS
}

#[test]
fn an_hour_of_silence_shuts_and_any_sign_opens() {
    let (_d, s, jo) = one();
    on(&s);
    let t = target(&s, &jo);
    accept(&s, "in_01", &to(&s, &jo, &[JO]));
    let mut now = NOW;
    for sign in ["good", "refused", "letter"] {
        now = an_hour(&s, now);
        assert_eq!(probe(&s, Probed::Silent, now), Gate::Shut);
        assert_eq!(s.mailbox_rcpt(JO).unwrap(), MailboxRcpt::TryLater);
        assert_eq!(what(&s)[0], "shut");
        // Told once.
        assert_eq!(probe(&s, Probed::Silent, now + MIN5), Gate::AsBefore);
        match sign {
            "good" => assert_eq!(probe(&s, Probed::Good, now), Gate::Opened),
            "refused" => assert_eq!(probe(&s, Probed::Refused, now), Gate::Opened),
            _ => {
                let end = MailboxCopyEnd::Delivered;
                s.settle_mailbox_copy(&t, "in_01", end, now).unwrap();
            }
        }
        assert!(takes(&s), "{sign}");
        assert_eq!(what(&s)[0], "opened");
        assert!(!s.wants_probe(&plane(&s)).unwrap() || sign != "letter");
    }
}

#[test]
fn a_refused_probe_never_shuts_and_begins_the_hour_anew() {
    let (_d, s, _) = one();
    on(&s);
    for n in 0..100 {
        let went = if n % 12 == 11 {
            Probed::Refused
        } else {
            Probed::Silent
        };
        assert_eq!(probe(&s, went, NOW + n * MIN5), Gate::AsBefore);
        assert!(takes(&s));
    }
    // By the row alone, so a restart keeps what was counted.
    assert_eq!(plane(&s).silent.unwrap().secs, 3 * MIN5);
}

#[test]
fn the_hour_is_what_was_listened_to() {
    let (_d, s, _) = one();
    on(&s);
    probe(&s, Probed::Silent, NOW);
    // Down for a day, or a clock that leaps and comes back.
    for now in [NOW + DAY, NOW + 900 * DAY, NOW + DAY, 0, NOW + DAY] {
        assert_eq!(probe(&s, Probed::Silent, now), Gate::AsBefore, "{now}");
    }
    assert!(takes(&s));
}

#[test]
fn a_probe_of_an_earlier_start_says_nothing() {
    let (_d, s, _) = one();
    let old = on(&s);
    let now = an_hour(&s, NOW);
    let other = MailboxPlane {
        state_seq: old.state_seq + 1,
        ..old.clone()
    };
    assert_eq!(
        s.note_probe(&other, Probed::Silent, now).unwrap(),
        Gate::AsBefore
    );
    assert!(takes(&s));
    assert_eq!(s.note_probe(&old, Probed::Silent, now).unwrap(), Gate::Shut);
    assert_eq!(
        s.note_probe(&other, Probed::Good, now).unwrap(),
        Gate::AsBefore
    );
    assert!(!takes(&s));
}

#[test]
fn only_what_the_vm_could_change_wants_a_probe() {
    let (_d, s, jo) = one();
    on(&s);
    let t = target(&s, &jo);
    let wants = || s.wants_probe(&plane(&s)).unwrap();
    accept(&s, "in_01", &to(&s, &jo, &[JO]));
    assert!(!wants(), "not tried yet");
    let hold = |why| s.hold_mailbox_copy(&t, "in_01", why, false, NOW).unwrap();
    hold(HeldWhy::NoRoom);
    assert!(!wants());
    hold(HeldWhy::Failed);
    assert!(wants());
    s.set_mailbox_copy_aside(&t, "in_01", NOW).unwrap();
    assert!(!wants());
    probe(&s, Probed::Silent, NOW);
    assert!(wants(), "until something is heard");
    probe(&s, Probed::Good, NOW);
    assert!(!wants());
    let stopped = MailboxPlane {
        state: PlaneState::Revoked,
        shut: true,
        ..plane(&s)
    };
    assert!(!s.wants_probe(&stopped).unwrap());
}

/// Refused at `RCPT`, repaired, and then its only letter is one the VM never takes.
#[tokio::test]
async fn a_repaired_mailbox_opens_though_its_letter_never_arrives() {
    let failed = || Tried::Held(HeldWhy::Failed, "silent".into());
    type Then = fn() -> Tried;
    let known: [Then; 2] = [
        || Tried::NotThisOne("554 at the letter".into()),
        || Tried::Held(HeldWhy::NoRoom, "full".into()),
    ];
    for then in known {
        let (_d, s, jo) = one();
        let t = target(&s, &jo);
        accept(&s, "in_01", &to(&s, &jo, &[JO]));
        let vms = Vms::new(|_| Tried::Held(HeldWhy::Refused, "550".into()));
        is_later(&Edge::new(&s, &vms).deliver("in_01", &t).await, "550");
        assert!(!takes(&s));
        is_later(
            &Edge::new(&s, &Vms::new(move |_| then()))
                .deliver("in_01", &t)
                .await,
            "",
        );
        assert!(takes(&s));
        assert!(matches!(
            state(&s, &t, "in_01"),
            MailboxCopyState::Waiting { held: Some(_) }
        ));
    }
    // Nothing was heard of the mailbox: only the reconciler can tell.
    let (_d, s, jo) = one();
    let t = target(&s, &jo);
    accept(&s, "in_01", &to(&s, &jo, &[JO]));
    s.hold_mailbox_copy(&t, "in_01", HeldWhy::Refused, false, NOW)
        .unwrap();
    let vms = Vms::new(move |_| failed());
    is_later(&Edge::new(&s, &vms).deliver("in_01", &t).await, "silent");
    assert!(!takes(&s));
    s.mailbox_applied(&t.mbx_id, &jo.id, jo.revision, "7")
        .unwrap();
    assert!(takes(&s));
}

#[tokio::test]
async fn a_lost_message_ends_on_record_and_the_project_can_see_it() {
    let (_d, s, jo) = one();
    let t = target(&s, &jo);
    let vms = Vms::new(|_| Tried::Stored);
    let edge = Edge::new(&s, &vms);
    let lost = |id: &str| DeliverMeta {
        body_lost: true,
        ..meta(id, Some(t.clone()))
    };
    for id in ["in_01", "in_02", "in_03"] {
        accept(&s, id, &to(&s, &jo, &[JO]));
    }
    s.set_mailbox_copy_aside(&t, "in_02", NOW).unwrap();
    assert_eq!(edge.deliver("in_03", &t).await, DeliverResponse::Delivered);
    for _ in 0..2 {
        for (id, says) in [
            ("in_01", DeliverResponse::Lost),
            ("in_02", DeliverResponse::Lost),
            ("in_03", DeliverResponse::Delivered),
        ] {
            assert_eq!(edge.give(&lost(id)).await, says, "{id}");
        }
        assert!(matches!(
            edge.give(&lost("in_09")).await,
            DeliverResponse::Hold { .. }
        ));
    }
    assert_eq!(vms.got(), 1, "a VM hears nothing of it");
    let told = s.mailbox_changes("a", 100).unwrap();
    let told: Vec<_> = told.iter().filter(|e| e.what == "mail_lost").collect();
    assert!(told.len() == 1 && told[0].count == 2, "one entry a day");
    assert!(told[0].address == JO && told[0].detail.contains("in_02"));
    // It is there after all.
    assert_eq!(edge.deliver("in_01", &t).await, DeliverResponse::Delivered);
    assert_eq!(edge.give(&lost("in_01")).await, DeliverResponse::Delivered);
    // Its record goes as any settled one's.
    for day in [0, 31, 32, 33] {
        s.gc_mail_inbound(NOW + day * DAY).unwrap();
    }
    assert_eq!(s.mailbox_copy(&t, "in_02").unwrap(), None);
    s.delete_mailbox_plane("a", NOW).unwrap();
    assert_eq!(edge.give(&lost("in_02")).await, DeliverResponse::Purged);
}

/// Many VMs that take a letter and say no more, with all the letters they can get.
#[tokio::test(start_paused = true)]
async fn a_slow_vm_rests_and_its_letters_go_back_at_once() {
    let (_d, s, jo) = one();
    let vms = Vms::new(|_| Tried::Stored);
    let edge = Edge::new(&s, &vms);
    let t = target(&s, &jo);
    accept(&s, "in_01", &to(&s, &jo, &[JO]));
    vms.hangs(JO);
    is_later(&edge.deliver("in_01", &t).await, "too slow");
    let begun = Instant::now();
    is_later(&edge.deliver("in_01", &t).await, "busy");
    assert!(begun.elapsed() < Duration::from_secs(1) && vms.got() == 1);
    let bo = with_letter(&s, "b", "bo", "in_05");
    assert_eq!(edge.deliver("in_05", &bo).await, DeliverResponse::Delivered);
    vms.hang.lock().unwrap().clear();
    sleep(OVER_AFTER).await;
    assert_eq!(edge.deliver("in_01", &t).await, DeliverResponse::Delivered);
}
