//! What `jkbase backup` prints, for made-up answers of the server.

use super::*;
use jkbase_common::backup::{BackupLimit, OutOfTime, WaitingFile};

const NOW: u64 = 1_000_000_000;
const HOUR: u64 = 3_600;

fn summary() -> BackupSummary {
    BackupSummary {
        project_id: "app".into(),
        on: true,
        items: vec![BackedUp {
            kind: "files".into(),
            since_unix: Some(NOW - 90 * HOUR),
            nightly: Some(CopyTimes {
                data_unix: NOW - 9 * HOUR,
                finished_unix: NOW - 8 * HOUR,
                checked_unix: Some(NOW - HOUR),
            }),
            hourly: None,
            newer_copy_bad: false,
            late: false,
            out_of_time: None,
            last_checked: None,
        }],
        not_covered: vec!["mail".into(), "disk".into()],
        limit: Some(BackupLimit {
            used_bytes: 850_000_000,
            used_files: 12,
            replaced_bytes: 0,
            limit_bytes: 1_000_000_000,
            limit_files: 2_000,
            used_percent: 85,
            full: false,
            full_since_unix: None,
        }),
        files: Some(FilesWaiting {
            copy: LastCopy::Current,
            ..FilesWaiting::default()
        }),
        disk: None,
    }
}

fn text(s: &BackupSummary) -> String {
    render(s, NOW).join("\n")
}

#[test]
fn a_backed_up_project_reads_so() {
    assert_eq!(
        render(&summary(), NOW),
        [
            "Backups of 'app' off the server:",
            "  Files:      last copy as of 9 hours ago (checked and good)",
            "  NOT copied: mailboxes, data disks: if the project has any, they are in no \
             backup off this server",
            "  Limit:      85% used by all projects of the account together: 850.00 MB of \
             1.00 GB, 12 of 2000 files",
            "  Waiting:    no files; the last copy has every one as it is now",
        ]
    );
}

/// Off is said first and plainly, and copies left from before are neither denied nor taken
/// for a backup of what is there now.
#[test]
fn off_says_nothing_is_sent() {
    let mut s = summary();
    (s.on, s.limit, s.files) = (false, None, None);
    s.items[0].late = true;
    let out = render(&s, NOW);
    assert!(out[0].ends_with("OFF."), "{out:?}");
    assert!(out[1].contains("changed since the copies below"));
    assert_eq!(out.len(), 3, "{out:?}");
    assert!(out[2].contains("last copy"));
    s.items[0].nightly = None;
    assert!(render(&s, NOW)[1].contains("lost, so is this project's data"));
}

#[test]
fn waiting_files_say_how_many_since_when_and_why() {
    let mut s = summary();
    s.limit.as_mut().unwrap().replaced_bytes = 5_000;
    s.files = Some(FilesWaiting {
        copy: LastCopy::Current,
        files: 1,
        bytes: 2_000,
        since_unix: Some(NOW - 60),
        why: Some(WaitingWhy::LimitReached),
        unreadable_files: 0,
        slow_pending_files: 3,
        slow_pending_bytes: 9_000,
        slow_files: 2,
        slow_bytes: 7_000,
    });
    let out = text(&s);
    for want in [
        "5.00 kB of it copies of files since overwritten",
        "1 file (2.00 kB) not sent yet as they are now, the longest since 1 minute ago",
        "doesn't fit in what is left",
        "back as they were 9 hours ago, without those",
        "3 files (9.00 kB) still to be moved there",
        "2 files (7.00 kB) kept there: off this server, but in that one place only",
    ] {
        assert!(out.contains(want), "{want}: {out}");
    }
    assert!(!out.contains("REACHED"), "85%: {out}");
    for (why, want) in [
        (WaitingWhy::Queued, "wait their turn"),
        (WaitingWhy::KeyPending, "encryption key"),
        (WaitingWhy::SendingFailing, "FAILING"),
        (WaitingWhy::Unknown, "doesn't know"),
    ] {
        s.files.as_mut().unwrap().why = Some(why);
        assert!(text(&s).contains(want), "{why:?}");
    }
}

/// Files the server can't read are told of beside whatever holds the others up, alone if all
/// are such, and marked in the list; never as backed up or merely waiting.
#[test]
fn unreadable_files_are_said() {
    let mut s = summary();
    let f = s.files.as_mut().unwrap();
    (f.files, f.why) = (3, Some(WaitingWhy::Queued));
    assert!(!text(&s).contains("READ"));
    s.files.as_mut().unwrap().unreadable_files = 2;
    let out = text(&s);
    for want in [
        "They wait their turn.",
        "But 2 of them the server CAN'T READ from its own disk as they were stored.",
        "no backup has it as it is now",
    ] {
        assert!(out.contains(want), "{want}: {out}");
    }
    let f = s.files.as_mut().unwrap();
    (f.unreadable_files, f.why) = (3, Some(WaitingWhy::Unreadable));
    let out = text(&s);
    for want in [
        "The server CAN'T READ them from its own disk as they were stored.",
        "no backup has it as it is now",
    ] {
        assert!(out.contains(want), "{want}: {out}");
    }
    assert!(!out.contains("turn") && !out.contains("But"), "{out}");

    let mut p = page();
    p.files[0].unreadable = true;
    assert!(render_files(&p, false, NOW)[0].contains("was sent; the server CAN'T READ it"));
    p.files[0].altered = true;
    let out = render_files(&p, false, NOW)[0].clone();
    assert!(
        out.contains("NOT THOSE STORED: uploading it again replaces it") && !out.contains("READ")
    );
}

/// "Reached" is said while it holds a file back, and not before.
#[test]
fn a_full_limit_is_reached_only_once_a_file_waits_for_it() {
    let mut s = summary();
    let l = s.limit.as_mut().unwrap();
    (l.full, l.full_since_unix) = (true, Some(NOW - 50 * HOUR));
    let out = text(&s);
    assert!(!out.contains("REACHED") && out.contains("No room is left"));
    let f = s.files.as_mut().unwrap();
    (f.files, f.why) = (1, Some(WaitingWhy::LimitReached));
    assert!(text(&s).contains("REACHED 2 days ago: new"));
    s.limit.as_mut().unwrap().full_since_unix = None;
    assert!(text(&s).contains("REACHED: new"));
}

/// Only a current copy with nothing waiting reads as "has every one": files sent but in no
/// good copy, or not known to be in one, say what a restore would bring instead.
#[test]
fn sent_is_not_said_to_be_backed_up() {
    let mut s = summary();
    for (copy, want) in [
        (LastCopy::Missing, "NO file can be restored"),
        (LastCopy::Behind, "back as they were 9 hours ago."),
        (LastCopy::Unknown, "can't tell"),
    ] {
        for waiting in [0, 1] {
            let f = s.files.as_mut().unwrap();
            (f.copy, f.files) = (copy, waiting);
            let out = text(&s);
            assert!(out.contains(want), "{out}");
            assert!(!out.contains("every one"), "{out}");
        }
    }
    // The newest good copy is what a restore takes.
    s.items[0].hourly = s.items[0].nightly.map(|c| CopyTimes {
        data_unix: NOW - 2 * HOUR,
        ..c
    });
    s.files.as_mut().unwrap().copy = LastCopy::Behind;
    assert!(text(&s).contains("back as they were 2 hours ago."));
    for slow_pending in [true, false] {
        let f = s.files.as_mut().unwrap();
        (f.copy, f.files) = (LastCopy::Current, 0);
        (f.slow_pending_files, f.slow_files) = (slow_pending.into(), (!slow_pending).into());
        let out = text(&s);
        assert!(
            out.contains("no files but those for the slow tier; the last copy has every other one"),
            "{out}"
        );
    }
}

/// It may have been lost at the provider, with the disk as sound as ever: only that it goes on
/// points at the disk. A bad copy of anything else doesn't.
#[test]
fn a_bad_disk_copy_does_not_say_that_the_disk_is_damaged() {
    let mut s = summary();
    s.items[0].kind = "disk".into();
    assert!(!text(&s).contains("DISK"));
    s.items[0].newer_copy_bad = true;
    let said = text(&s);
    assert!(said.contains("The newest copy can't be used. The last good one"));
    assert!(said.contains("If this goes on, the app's DISK itself may be damaged"));
    s.items[0].kind = "database".into();
    assert!(!text(&s).contains("DISK"));
}

/// What was never copied, is late or was found bad is said, and so are figures that couldn't
/// be read; a project with nothing to copy isn't told that something is missing.
#[test]
fn missing_late_and_bad_copies_are_said() {
    let mut s = summary();
    s.items[0].newer_copy_bad = true;
    assert!(text(&s).contains("found bad"));
    s.items[0].late = true;
    assert!(text(&s).contains("LATE: no nightly copy"));
    assert!(!text(&s).contains("FINISH"));
    for (copies, want) in [(1, "One was begun"), (3, "3 were begun")] {
        let files = 512_000;
        s.items[0].out_of_time = Some(OutOfTime { copies, files });
        let out = text(&s);
        assert!(out.contains(want), "{out}");
        assert!(
            out.contains("DIDN'T FINISH within the time a copy has: the project had 512000 files")
        );
    }
    s.items[0].nightly = None;
    assert!(text(&s).contains("NO good copy yet, first due 3 days ago"));
    s.items[0].kind = "database".into();
    s.items[0].since_unix = None;
    assert!(text(&s).contains("  Database:   NO copy yet"));
    s.files = None;
    assert!(text(&s).contains("Waiting:    unknown"));
    s.items.clear();
    s.files = Some(FilesWaiting {
        copy: LastCopy::NoStore,
        ..FilesWaiting::default()
    });
    let out = text(&s);
    assert!(out.contains("no object store or database"), "{out}");
    assert!(
        !out.contains("Waiting") && out.contains("mailboxes"),
        "{out}"
    );
}

fn page() -> WaitingFilesPage {
    WaitingFilesPage {
        on: true,
        files: vec![WaitingFile {
            bucket: "pics".into(),
            key: "a\x1b[2J\n\u{202e}\u{1f600}é".into(),
            bytes: 5,
            since_unix: None,
            older_sent: true,
            unreadable: false,
            altered: false,
        }],
        next: Some("ab12".into()),
    }
}

/// A key can't act on the terminal, in either form, and JSON gives it back whole.
#[test]
fn names_are_listed_without_acting_on_the_terminal() {
    let out = render_files(&page(), false, NOW);
    assert_eq!(
        out,
        [
            "pics/a\\u{1b}[2J\\n\\u{202e}\u{1f600}é  5 B  waiting since unknown; an older \
             version was sent",
            "More: jkbase backup --files --after ab12",
        ]
    );
    let json = ascii_json(&serde_json::to_vec(&page()).unwrap()).unwrap();
    assert!(json.chars().all(|c| c == ' ' || c.is_ascii_graphic()));
    let back: WaitingFilesPage = serde_json::from_str(&json).unwrap();
    assert_eq!(back, page());
}

/// `--json` is the server's own answer: what this version doesn't know is still in it, and
/// what isn't JSON isn't printed.
#[test]
fn json_keeps_what_a_newer_server_says() {
    let body = "{\"why\":\"on-strike\", \"new\":[1.50,\"é\x7f\u{1f600}\"]}";
    assert_eq!(
        ascii_json(body.as_bytes()).unwrap(),
        r#"{"why":"on-strike", "new":[1.50,"\u00e9\u007f\ud83d\ude00"]}"#
    );
    for bad in [
        &b"<html>\x1b[2J"[..],
        b"{} {}",
        b"",
        b"\"\xff\"",
        b"\"\x1b\"",
    ] {
        assert!(ascii_json(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn an_empty_list_and_off_are_told_apart() {
    let mut p = page();
    p.files.clear();
    assert!(render_files(&p, false, NOW)[0].starts_with("No files wait to be sent."));
    assert!(render_files(&p, true, NOW)[0].starts_with("No more files wait"));
    p.on = false;
    assert!(render_files(&p, false, NOW)[0].contains("OFF"));
}

#[test]
fn times_read_as_people_say_them() {
    for (secs, want) in [
        (0, "just now"),
        (59, "just now"),
        (60, "1 minute ago"),
        (3_599, "59 minutes ago"),
        (3_600, "1 hour ago"),
        (172_799, "47 hours ago"),
        (172_800, "2 days ago"),
    ] {
        assert_eq!(ago(NOW - secs, NOW), want);
    }
    assert_eq!(
        ago(NOW + 9, NOW),
        "just now",
        "this machine's clock is behind"
    );
}

/// The disk has lines only when the server's answer has it ([`a_backed_up_project_reads_so`]).
#[test]
fn a_disk_the_server_tells_of_is_shown() {
    let mut s = summary();
    s.disk = Some(jkbase_common::disk_backup::DiskBackup {
        offered: true,
        enabled: false,
        since_unix: None,
        has_disk: false,
        bytes_in_use: None,
        full_month_micro_usd: None,
        cost: None,
        pricing: jkbase_common::disk_backup::PRICING,
        kept_after_off_days: 30,
        last_attempt: None,
    });
    assert!(text(&s).contains("Disk:       no data disk to back up"));
}

/// Copied, checked and how far are told apart; what a check read is said in the words the server names.
#[test]
fn a_mail_copy_is_never_just_good() {
    let at = |data, checked_unix| CopyTimes {
        data_unix: NOW - data,
        finished_unix: NOW - data,
        checked_unix,
    };
    let mut item = BackedUp {
        kind: "mail".into(),
        since_unix: Some(NOW - 90 * HOUR),
        nightly: None,
        hourly: None,
        newer_copy_bad: false,
        late: false,
        out_of_time: None,
        last_checked: None,
    };
    let said = |item: &BackedUp| {
        let mut out = Vec::new();
        copies(item, true, NOW, &mut out);
        let said = out.join("\n");
        assert!(said.contains("up to a day of mail is lost"), "{said}");
        said
    };
    let none = said(&item);
    assert!(none.contains("NO good copy yet"), "{none}");
    assert!(!none.contains("Copied, but"), "{none}");

    item.nightly = Some(at(5 * HOUR, None));
    let copied = said(&item);
    assert!(
        copied.contains("as of 5 hours ago (not checked yet)"),
        "{copied}"
    );
    assert!(copied.contains("no copy was checked yet"), "{copied}");

    item.nightly = Some(at(5 * HOUR, Some(NOW - HOUR)));
    item.last_checked = Some(jkbase_common::backup::CheckedCopy {
        copy: at(5 * HOUR, Some(NOW - HOUR)),
        read: vec!["mail".into()],
        newest_may_be_missing: None,
    });
    let checked = said(&item);
    assert!(!checked.contains("good"), "{checked}");
    let how = "Checked 1 hour ago: the copy as of 5 hours ago. Opened and read in it: letters; \
               not checked: calendars, contacts, files";
    assert!(checked.contains(how), "{checked}");

    assert!(checked.contains("isn't known"), "{checked}");
    item.last_checked.as_mut().unwrap().newest_may_be_missing = Some(true);
    let cut = said(&item);
    assert!(
        cut.contains("may be missing from it, amount unknown"),
        "{cut}"
    );
    item.last_checked.as_mut().unwrap().newest_may_be_missing = Some(false);
    let whole = said(&item);
    assert!(!whole.contains("newest changes"), "{whole}");

    let read = &mut item.last_checked.as_mut().unwrap().read;
    read.extend(["calendars", "contacts", "files", "tasks"].map(String::from));
    let wider = said(&item);
    assert!(
        wider.contains("letters, calendars, contacts, files, tasks"),
        "{wider}"
    );
    assert!(!wider.contains("not checked"), "{wider}");
}
