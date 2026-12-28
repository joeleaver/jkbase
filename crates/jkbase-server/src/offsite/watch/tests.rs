//! The watch over a real control store and outbox directory, with reports signed as the keeper
//! signs them.

use super::*;
use crate::offsite::files_copy::FILES_ITEM;
use crate::offsite::files_send::tests::{PROJECT, Rig, TENANT, rig};
use jkbase_backup::report::{CopyName, Email, Kept, ReportKey, Subject, Versions};
use jkbase_backup::{ItemId, ItemKind};
use jkbase_common::backup_status::{Problem, ProblemKind};
use jkbase_control::store::{CopySchedule, CopyVerdict, Project, SentObject, TenantQuotaLimits};

const HOUR: u64 = 60 * 60;
pub(super) const DAY: u64 = 24 * HOUR;

pub(super) struct Bench {
    pub(super) r: Rig,
    pub(super) dir: tempfile::TempDir,
    key: ReportKey,
    board: Arc<BackupBoard>,
    pub(super) watch: Watch,
    pub(super) now: u64,
}

pub(super) async fn bench() -> Bench {
    let (r, dir, key) = (
        rig().await,
        tempfile::tempdir().unwrap(),
        ReportKey::generate(),
    );
    let board = Arc::new(BackupBoard::new(None));
    let watch = watch(&r, dir.path(), Some(&key), &board);
    let now = now_unix();
    r.control.record_control_store_sent(now, "v1").unwrap();
    Bench {
        r,
        dir,
        key,
        board,
        watch,
        now,
    }
}

fn watch(
    r: &Rig,
    dir: &std::path::Path,
    key: Option<&ReportKey>,
    board: &Arc<BackupBoard>,
) -> Watch {
    let files = FilesSource::default();
    let _ = files.set(r.svc.clone());
    let setup = ReportsSetup {
        key: key.map(ReportKey::verifier),
        dir: dir.into(),
        bucket: "nightly".into(),
        watch_token_sha256: None,
        set_aside: SetAside::new(),
    };
    Watch::new(setup, r.control.clone(), files, board.clone())
}

pub(in crate::offsite) fn report(seq: u64, run_unix: u64) -> KeeperReport {
    KeeperReport {
        format: KeeperReport::FORMAT,
        seq,
        bucket: "nightly".into(),
        run_unix,
        deletion: Deletion::On,
        verdicts: vec![],
        gone: FileIds::new([]),
        gone_copies: vec![],
        gone_hourly: FileIds::new([]),
        gone_others: vec![],
        deleting: Versions::default(),
        listed: None,
        kept: None,
        alerts: vec![],
        large_deletion: None,
    }
}

pub(super) fn verdict(record: &str, good: bool, checked_unix: u64) -> Verdict {
    Verdict {
        copy: CopyName {
            record: record.into(),
            version_id: "v1".into(),
        },
        good,
        checked_unix,
        why: None,
        newest_may_be_missing: false,
        whole_store: false,
    }
}

pub(super) fn copied(control: &Store, project: &str, record: &str, seq: u64) -> ItemId {
    let g = control.project_generation(project).unwrap().unwrap();
    let item = control
        .backup_item(project, &g, ItemKind::Files, FILES_ITEM)
        .unwrap();
    let sent = SentObject {
        name: record.into(),
        version_id: "v1".into(),
    };
    control
        .record_files_copy(&item, sent, now_unix(), seq, CopySchedule::Nightly, None)
        .unwrap();
    item
}

impl Bench {
    pub(super) fn path(&self, seq: u64) -> PathBuf {
        self.dir.path().join(format!("{seq:020}.report"))
    }

    pub(super) fn leave(&self, r: &KeeperReport) {
        std::fs::write(self.path(r.seq), r.sign(&self.key).unwrap()).unwrap();
    }

    pub(super) async fn look(&mut self, now: u64) -> BackupStatus {
        self.watch.look(now).await;
        self.board.get()
    }

    pub(super) fn last(&self) -> Option<u64> {
        self.r.control.keeper_state().unwrap().last.map(|l| l.seq)
    }

    pub(super) fn verdict_of(&self, item: &ItemId) -> Option<CopyVerdict> {
        self.r.control.list_backup_copies(item).unwrap()[0].verdict
    }

    pub(super) fn confirmed(&self) -> Option<u64> {
        self.r.control.confirmed_index_seq(PROJECT).unwrap()
    }
}

pub(super) fn has(status: &BackupStatus, what: ProblemKind, project: Option<&str>) -> bool {
    let mut all = status.problems.iter();
    all.any(|p| p.what == what && p.project_id.as_deref() == project)
}

pub(super) fn says(status: &BackupStatus, text: &str) -> bool {
    status.alerts.iter().any(|a| a.contains(text))
}

/// A good verdict confirms the sequence the catalogue has for that copy; one for a copy or
/// version it doesn't know, nothing.
#[tokio::test]
async fn a_verdict_confirms_the_very_copy_it_names() {
    let mut b = bench().await;
    let item = copied(&b.r.control, PROJECT, "r/a", 42);
    let mut r = report(5, b.now);
    let mut other = verdict("r/a", true, b.now);
    other.copy.version_id = "v2".into();
    r.verdicts = vec![other, verdict("r/unknown", true, b.now)];
    b.leave(&r);
    b.look(b.now).await;
    assert_eq!((b.last(), b.confirmed()), (Some(5), None));

    let mut r = report(6, b.now);
    r.verdicts = vec![
        verdict("r/unknown", true, b.now),
        verdict("r/a", true, b.now),
    ];
    b.leave(&r);
    let s = b.look(b.now).await;
    assert_eq!(b.confirmed(), Some(42));
    assert!(b.verdict_of(&item).unwrap().good);
    assert!(s.alerts.is_empty(), "{:?}", s.alerts);
}

/// How far the check went comes with it, by the way of one report's many and by that of one alone.
#[tokio::test]
async fn how_far_a_check_went_reaches_the_catalogue() {
    for alone in [false, true] {
        let mut b = bench().await;
        let item = copied(&b.r.control, PROJECT, "r/a", 42);
        let mut r = report(5, b.now);
        let mut far = verdict("r/a", true, b.now);
        (far.newest_may_be_missing, far.whole_store) = (true, true);
        r.verdicts = vec![far];
        if alone {
            // Another copy's row that can't be read has each recorded by itself.
            let other = b.r.control.project_generation(PROJECT).unwrap().unwrap();
            let other = (b.r.control)
                .backup_item(PROJECT, &other, ItemKind::Files, "of-another")
                .unwrap();
            let sent = SentObject {
                name: "r/b".into(),
                version_id: "v1".into(),
            };
            (b.r.control)
                .record_files_copy(&other, sent, b.now, 43, CopySchedule::Nightly, None)
                .unwrap();
            jkbase_control::store::test_support::plant_item_row(&b.r.control, &other, b"{");
            r.verdicts.push(verdict("r/b", true, b.now));
        }
        b.leave(&r);
        b.look(b.now).await;
        let kept = b.verdict_of(&item).unwrap();
        assert!(kept.newest_may_be_missing && kept.whole_store, "{alone}");
    }
}

/// Nothing changes by a report that is forged, cut off, misfiled, about another bucket, too old
/// or of a time to come; each is shown as refused.
#[tokio::test]
async fn a_report_that_is_not_right_changes_nothing() {
    let mut b = bench().await;
    let item = copied(&b.r.control, PROJECT, "r/a", 42);
    let with = |seq, run| {
        let mut r = report(seq, run);
        r.verdicts = vec![verdict("r/a", true, b.now)];
        r
    };
    let whole = with(12, b.now).sign(&b.key).unwrap();
    let forged = with(11, b.now).sign(&ReportKey::generate()).unwrap();
    std::fs::write(b.path(11), forged).unwrap();
    std::fs::write(b.path(12), &whole[..whole.len() - 1]).unwrap();
    std::fs::write(b.path(13), &whole).unwrap();
    let mut elsewhere = with(14, b.now);
    elsewhere.bucket = "other".into();
    b.leave(&elsewhere);
    b.leave(&with(15, b.now - 15 * DAY));
    b.leave(&with(16, b.now + DAY));
    let s = b.look(b.now).await;
    assert_eq!((b.last(), b.confirmed()), (None, None));
    assert!(b.verdict_of(&item).is_none());
    assert_eq!(s.refused.len(), 6, "{:?}", s.refused);
    assert!(says(&s, "6 at fault"));

    // The clock was behind: the last one's time has come.
    b.look(b.now + DAY).await;
    assert_eq!((b.last(), b.confirmed()), (Some(16), Some(42)));
}

/// P0-RPT-1: a link, a pipe, a directory or a file too large is refused, and none is waited on.
#[tokio::test]
async fn only_a_plain_file_of_bounded_size_is_read() {
    let mut b = bench().await;
    let real = b.dir.path().join("real");
    std::fs::write(&real, report(21, b.now).sign(&b.key).unwrap()).unwrap();
    std::os::unix::fs::symlink(&real, b.path(21)).unwrap();
    let pipe = std::ffi::CString::new(b.path(22).to_str().unwrap()).unwrap();
    // SAFETY: `pipe` is a valid C string for the call.
    assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
    std::fs::create_dir(b.path(23)).unwrap();
    let large = std::fs::File::create(b.path(24)).unwrap();
    large
        .set_len(jkbase_backup::report::MAX_REPORT + 1)
        .unwrap();
    std::fs::write(b.dir.path().join("+25.report"), "junk").unwrap();
    let s = b.look(b.now).await;
    assert_eq!(b.last(), None);
    assert_eq!(s.refused.len(), 4, "{:?}", s.refused);
    for (said, why) in s
        .refused
        .iter()
        .zip(["link", "regular", "regular", "too large"])
    {
        assert!(said.contains(why), "{said}");
    }
}

/// P0-RPT-2, over a restart: the last number is the control store's to remember.
#[tokio::test]
async fn an_older_or_repeated_report_changes_nothing_even_after_a_restart() {
    let mut b = bench().await;
    let item = copied(&b.r.control, PROJECT, "r/a", 42);
    b.leave(&report(9, b.now));
    b.look(b.now).await;
    assert_eq!(b.last(), Some(9));
    for seq in [8, 9] {
        let mut r = report(seq, b.now);
        r.verdicts = vec![verdict("r/a", true, b.now)];
        b.leave(&r);
    }
    b.watch = watch(&b.r, b.dir.path(), Some(&b.key), &b.board);
    let s = b.look(b.now).await;
    assert_eq!((b.last(), b.confirmed()), (Some(9), None));
    assert!(b.verdict_of(&item).is_none() && s.refused.is_empty());
}

/// Three days without a report, counted from when reports were turned on, then from the last
/// one's run, whatever restarts there were. A clock set back can't be counted from: said at once.
#[tokio::test]
async fn three_days_without_a_report_are_said() {
    let mut b = bench().await;
    let silent = "no valid report from the keeper";
    assert!(!says(&b.look(b.now).await, silent));
    b.watch = watch(&b.r, b.dir.path(), Some(&b.key), &b.board);
    assert!(!says(&b.look(b.now + 3 * DAY - 1).await, silent));
    let s = b.look(b.now + 3 * DAY).await;
    assert!(says(&s, silent) && says(&s, "nor ever before"));

    b.leave(&report(1, b.now + 3 * DAY));
    assert!(!says(&b.look(b.now + 6 * DAY - 1).await, silent));
    assert!(says(&b.look(b.now + 6 * DAY).await, silent));
    assert!(says(
        &b.look(b.now - 30 * DAY).await,
        "nobody knows how long"
    ));
}

/// Without a key nothing is read, and the status says reports are off. That is no alert, unless the
/// outside check is set up: it would hear for ever that all is well.
#[tokio::test]
async fn without_a_key_no_report_is_read() {
    let mut b = bench().await;
    b.leave(&report(1, b.now));
    b.watch = watch(&b.r, b.dir.path(), None, &b.board);
    b.look(b.now).await;
    let s = b.look(b.now + DAY).await;
    assert_eq!(b.last(), None);
    assert!(!s.reports_on && s.alerts.is_empty(), "{:?}", s.alerts);

    b.watch.asked = true;
    let s = b.look(b.now + DAY).await;
    assert!(!s.reports_on && s.alerts.len() == 1, "{:?}", s.alerts);
    assert!(says(&s, "no keeper_report_key"));
    b.watch = watch(&b.r, b.dir.path(), Some(&b.key), &b.board);
    b.watch.asked = true;
    let s = b.look(b.now + DAY).await;
    assert!(s.reports_on && s.alerts.is_empty(), "{:?}", s.alerts);
}

/// The config's token is what tells the watch that somebody asks.
#[tokio::test]
async fn a_token_in_the_config_means_the_check_outside_asks() {
    let b = bench().await;
    for token in [None, Some([7; 32])] {
        let setup = ReportsSetup {
            watch_token_sha256: token,
            ..ReportsSetup::default()
        };
        let files = FilesSource::default();
        let w = Watch::new(setup, b.r.control.clone(), files, b.board.clone());
        assert_eq!(w.asked, token.is_some());
    }
}

/// What never had a copy comes from the server's own list: here a database with no item at all,
/// and an object store. Since when is remembered over a restart.
#[tokio::test]
async fn a_thing_never_copied_is_said_after_two_days() {
    let mut b = bench().await;
    b.r.add_project("dbonly", TENANT);
    b.r.control
        .set_deployed_tier("dbonly", "colocated")
        .unwrap();
    let s = b.look(b.now).await;
    assert_eq!((s.items, s.problems.len()), (2, 0), "{:?}", s.problems);
    b.watch = watch(&b.r, b.dir.path(), Some(&b.key), &b.board);
    let later = b.now + 2 * DAY + 60;
    b.r.control.record_control_store_sent(later, "v1").unwrap();
    let s = b.look(later).await;
    assert!(has(&s, ProblemKind::NeverCopied, Some("dbonly")));
    assert!(has(&s, ProblemKind::NeverCopied, Some(PROJECT)));
    assert!(says(&s, "2 things of 1 owners: never backed up"));
    assert!(!s.alerts.iter().any(|a| a.contains("dbonly")));
}

/// Two days without a new copy, ten without a good one, and a bad one at once; the control
/// store's alike.
#[tokio::test]
async fn late_bad_and_unchecked_copies_are_said() {
    let mut b = bench().await;
    copied(&b.r.control, PROJECT, "r/a", 42);
    let mut r = report(1, b.now);
    r.verdicts = vec![
        verdict("r/a", false, b.now),
        verdict(names::CONTROL_STORE, false, b.now),
    ];
    b.leave(&r);
    let s = b.look(b.now).await;
    for project in [Some(PROJECT), None] {
        assert!(has(&s, ProblemKind::BadCopy, project));
        assert!(!has(&s, ProblemKind::NoNewCopy, project));
    }
    let s = b.look(b.now + 2 * DAY + 60).await;
    for project in [Some(PROJECT), None] {
        assert!(has(&s, ProblemKind::NoNewCopy, project));
        assert!(!has(&s, ProblemKind::NoGoodCopy, project));
    }
    let s = b.look(b.now + 10 * DAY + 60).await;
    for project in [Some(PROJECT), None] {
        assert!(has(&s, ProblemKind::NoGoodCopy, project));
    }
    let mut r = report(2, b.now + 10 * DAY);
    r.verdicts = vec![
        verdict("r/a", true, b.now + 10 * DAY),
        verdict(names::CONTROL_STORE, true, b.now + 10 * DAY),
    ];
    b.leave(&r);
    let s = b.look(b.now + 10 * DAY).await;
    for project in [Some(PROJECT), None] {
        assert!(!has(&s, ProblemKind::BadCopy, project));
    }
}

/// A verdict checked at a time to come is not recorded: no later one could correct it.
#[tokio::test]
async fn a_verdict_of_a_time_to_come_is_passed_over() {
    let mut b = bench().await;
    let item = copied(&b.r.control, PROJECT, "r/a", 42);
    let mut r = report(1, b.now);
    r.verdicts = vec![verdict("r/a", true, b.now + 30 * DAY)];
    b.leave(&r);
    b.look(b.now).await;
    assert_eq!((b.last(), b.confirmed()), (Some(1), None));
    assert!(b.verdict_of(&item).is_none());
}

/// P0-RPT-3: a slug deleted and registered again gets nothing from its predecessor's copies, and
/// the predecessor's trouble is not said of it.
#[tokio::test]
async fn a_slug_registered_again_owes_nothing_to_the_old_copies() {
    let mut b = bench().await;
    let old = copied(&b.r.control, PROJECT, "r/old", 900);
    b.look(b.now).await;
    b.r.control.tombstone_project(PROJECT).unwrap().unwrap();
    assert!(b.r.control.clear_project_tombstone(PROJECT).unwrap());
    b.r.add_project(PROJECT, "z-new");
    let mut r = report(1, b.now);
    r.verdicts = vec![verdict("r/old", true, b.now)];
    r.alerts = vec![Alert::NoGoodCopy {
        subject: Subject::Item(old),
        last_good_unix: None,
    }];
    b.leave(&r);
    let s = b.look(b.now).await;
    assert_eq!((b.last(), b.confirmed()), (Some(1), None));
    assert!(s.problems.is_empty(), "{:?}", s.problems);
}

/// The keeper's own alerts, a large deletion (for three days) and what stops deleting are told
/// outside as counts and times alone; the operator's status has the words, but no control bytes.
#[tokio::test]
async fn the_keepers_words_stay_here_and_their_number_goes_out() {
    let mut b = bench().await;
    let mut r = report(1, b.now);
    r.deletion = Deletion::Blocked(vec!["SECRET listing".into()]);
    r.alerts = (0..150)
        .map(|n| Alert::Keeper {
            message: format!("SECRET {n}\x1b{}", "é".repeat(MESSAGE_BYTES)),
        })
        .collect();
    r.kept = Some(Kept {
        nightly: Held {
            copies: 1,
            files: 2,
            bytes: 3,
        },
        hourly: Held::default(),
    });
    r.large_deletion = Some(Email {
        subject: "SECRET subject".into(),
        body: "SECRET body".into(),
    });
    b.leave(&r);
    std::fs::write(b.path(2), "SECRET junk").unwrap();
    let s = b.look(b.now).await;
    assert_eq!(s.alerts.len(), 3, "{:?}", s.alerts);
    assert!(says(&s, "the keeper reports 150 things"));
    assert!(says(&s, "a large deletion 0 hours ago"));
    assert!(says(&s, "1 at fault"));
    assert!(!says(&s, "SECRET"), "{:?}", s.alerts);

    assert_eq!(s.large_deletions[0].body, "SECRET body");
    let seen = s.last_report.unwrap();
    assert_eq!(seen.blocked_by, ["SECRET listing"]);
    assert_eq!((seen.says.len(), seen.says_left_out), (MOST_OWN, 50));
    assert!(seen.says[7].starts_with("SECRET 7") && !seen.says[7].contains('\x1b'));
    assert_eq!(seen.nightly.unwrap().bytes, 3);
    let logged: Vec<_> = b.watch.said.keys().collect();
    assert!(logged.iter().any(|k| k.starts_with("keeper SECRET 7")));

    assert!(says(&b.look(b.now + 2 * DAY).await, "a large deletion"));
    assert!(!says(&b.look(b.now + 3 * DAY).await, "a large deletion"));
}

/// A file that couldn't be opened is tried at every look, so that mending it is enough.
#[tokio::test]
async fn a_report_that_could_not_be_opened_is_taken_once_it_can_be() {
    let mut b = bench().await;
    let real = b.dir.path().join("real");
    std::fs::write(&real, report(7, b.now).sign(&b.key).unwrap()).unwrap();
    std::os::unix::fs::symlink(&real, b.path(7)).unwrap();
    assert!(says(&b.look(b.now).await, "1 at fault"));
    std::fs::rename(&real, b.path(7)).unwrap();
    let s = b.look(b.now).await;
    assert_eq!(b.last(), Some(7));
    assert!(s.refused.is_empty() && s.alerts.is_empty());
}

/// A look that panics, the first too, is an alert at once, and the next one's result replaces it.
#[tokio::test]
async fn a_look_that_panics_is_said_until_the_next() {
    let mut b = bench().await;
    guarded(&b.board, async { panic!("in a test") }).await;
    let s = b.board.get();
    assert_eq!(s.looked_unix, None);
    assert!(says(&s, "failed while looking"));
    guarded(&b.board, b.watch.look(b.now)).await;
    let s = b.board.get();
    assert!(s.looked_unix.is_some() && s.alerts.is_empty());
}

/// One owner's many things wrong neither push another's out of the list nor out of the count.
#[tokio::test]
async fn one_owner_hides_no_other() {
    let mut b = bench().await;
    let project = |id: String| Project {
        id: id.clone(),
        name: id,
        tenant_id: Some("flood".into()),
        ..b.r.control.get_project(PROJECT).unwrap().unwrap()
    };
    let many = |q| TenantQuotaLimits {
        projects_max: u32::MAX,
        ..q
    };
    b.r.control.update_tenant_quota("flood", many).unwrap();
    for n in 0..MOST_PROBLEMS + 20 {
        let p = project(format!("a{n:04}"));
        b.r.control.create_project(&p).unwrap();
        let g = b.r.control.project_generation(&p.id).unwrap().unwrap();
        b.r.control
            .note_backup_item(&p.id, &g, ItemKind::Files, FILES_ITEM)
            .unwrap();
    }
    b.look(b.now).await;
    let s = b.look(b.now + 2 * DAY + 60).await;
    assert_eq!(s.problems.len(), MOST_PROBLEMS);
    assert!(s.problems_left_out >= 20);
    assert!(has(&s, ProblemKind::NeverCopied, Some(PROJECT)));
    let total = MOST_PROBLEMS + 21;
    assert!(
        says(&s, &format!("{total} things of 2 owners")),
        "{:?}",
        s.alerts
    );
}

/// An outbox that isn't there, or can't be read, is said, and the rest is still looked at.
#[tokio::test]
async fn an_outbox_that_cannot_be_read_is_said() {
    let mut b = bench().await;
    let gone = b.dir.path().join("gone");
    b.watch = watch(&b.r, &gone, Some(&b.key), &b.board);
    let s = b.look(b.now).await;
    assert_eq!((s.refused.len(), s.items), (1, 1));
    assert!(says(&s, "can't all be used"));
}

/// Another key's reports are numbered anew: the old key's last number doesn't hold them off.
#[tokio::test]
async fn a_new_key_starts_the_order_again() {
    let mut b = bench().await;
    b.leave(&report(50, b.now));
    b.look(b.now).await;
    std::fs::remove_file(b.path(50)).unwrap();
    b.key = ReportKey::generate();
    b.watch = watch(&b.r, b.dir.path(), Some(&b.key), &b.board);
    b.leave(&report(2, b.now));
    b.look(b.now).await;
    assert_eq!(b.last(), Some(2));
}

/// While a restored mail disk isn't through, no copy of it is made: that is an alert two days after the
/// last one, as for any other reason, so a restore nobody finishes is noticed.
#[tokio::test]
async fn a_restore_that_takes_days_is_said() {
    let mut b = bench().await;
    let store = b.r.control.clone();
    store.approve_mail(PROJECT, "", 1).unwrap();
    (store.enable_mailboxes(PROJECT, TENANT, 1 << 20, 1)).unwrap();
    let seen = store.mailbox_plane(PROJECT).unwrap().unwrap();
    let seen = store.record_mail_vm(&seen).unwrap().plane;
    let on = store.step_mailbox_plane(&seen, jkbase_control::store::PlaneStep::On);
    on.unwrap().unwrap();
    let item = store.mail_disk_item(PROJECT, &seen.mbx_id).unwrap();
    let sent = SentObject {
        name: "r/mail".into(),
        version_id: "v1".into(),
    };
    let main = jkbase_control::store::CopyFile {
        file_id: "f".into(),
        version_id: "v1".into(),
        sealed_size: 1,
        sealed_sha256: String::new(),
        inner_size: 1,
        encoding: "zstd".into(),
        data_size: 1,
        data_sha256: String::new(),
    };
    (store.record_mail_disk_copy(&item.unwrap(), sent, b.now, main)).unwrap();
    store
        .hold_restored_mail(PROJECT, &seen.mbx_id, 7, 5, b.now)
        .unwrap();
    for (days, said) in [(1, false), (3, true)] {
        let s = b.look(b.now + days * DAY).await;
        let late = |p: &Problem| p.kind == "mail" && p.what == ProblemKind::NoNewCopy;
        assert_eq!(s.problems.iter().any(late), said, "{days}");
    }
}
