//! `jkbase backup`: when the project was last backed up off the server, how much of the
//! account's limit that uses, and whether files wait to be sent, and why. `--files` lists those.
//!
//! The server decides what to tell (`GET /projects/{id}/backup`); this only words it, and `--json`
//! prints its answer itself, so nothing newer than this program is lost. **A file sent is not
//! backed up until a copy names it**: that all are is said only when the server says so
//! ([`FilesWaiting::all_backed_up`]). Bucket and key names are printed escaped ([`printable`]):
//! whoever may upload to a project must not get to drive its owner's terminal.

use super::resolve_project_id;
use jkbase_common::backup::{
    BackedUp, BackupLimit, BackupSummary, CopyTimes, FilesWaiting, LastCopy, WaitingFilesPage,
    WaitingWhy, printable,
};
use jkbase_common::slow_tier::fmt_decimal_bytes as b;

/// What `--files` asks for.
pub(super) struct ListFiles {
    pub(super) after: Option<String>,
    pub(super) limit: usize,
}

pub(super) async fn run_backup(
    project: Option<String>,
    files: Option<ListFiles>,
    json: bool,
    api: String,
) -> anyhow::Result<()> {
    let project_id = resolve_project_id(project)?;
    let token =
        crate::credentials::load_token()?.ok_or_else(|| anyhow::anyhow!("not authenticated"))?;
    let client = crate::credentials::authenticated_client(&token);
    let url = format!("{api}/projects/{project_id}/backup");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let lines = match files {
        None => {
            let body = fetch(client.get(url), &project_id).await?;
            if json {
                vec![ascii_json(&body)?]
            } else {
                render(&serde_json::from_slice(&body)?, now)
            }
        }
        Some(list) => {
            let mut req = client
                .get(format!("{url}/waiting"))
                .query(&[("limit", list.limit)]);
            let more = list.after.is_some();
            if let Some(after) = list.after {
                req = req.query(&[("cursor", after)]);
            }
            let body = fetch(req, &project_id).await?;
            if json {
                vec![ascii_json(&body)?]
            } else {
                render_files(&serde_json::from_slice(&body)?, more, now)
            }
        }
    };
    for line in lines {
        println!("{line}");
    }
    Ok(())
}

async fn fetch(req: reqwest::RequestBuilder, project_id: &str) -> anyhow::Result<Vec<u8>> {
    let resp = req.send().await?;
    match resp.status() {
        reqwest::StatusCode::NOT_FOUND => anyhow::bail!(
            "project '{project_id}' not found (or the server is too old to tell of backups)"
        ),
        reqwest::StatusCode::BAD_REQUEST => {
            anyhow::bail!("the server doesn't know that --after value; start again without it")
        }
        s if !s.is_success() => anyhow::bail!("failed to fetch the backup state ({s})"),
        _ => Ok(resp.bytes().await?.to_vec()),
    }
}

/// The server's JSON as it is, in ASCII alone: `printable` for those who parse it. Refused if it
/// isn't JSON, as what comes out must be.
fn ascii_json(body: &[u8]) -> anyhow::Result<String> {
    serde_json::from_slice::<serde::de::IgnoredAny>(body)
        .map_err(|e| anyhow::anyhow!("the server's answer isn't JSON: {e}"))?;
    let mut out = String::with_capacity(body.len());
    for c in std::str::from_utf8(body)?.chars() {
        if c.is_ascii() && c != '\x7f' {
            out.push(c);
        } else {
            // Only ever inside a string, where a pair of escapes is one character.
            for unit in c.encode_utf16(&mut [0; 2]) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    Ok(out)
}

/// How long before `now` `t` was, as people say it.
fn ago(t: u64, now: u64) -> String {
    let secs = now.saturating_sub(t);
    let (n, unit) = match secs {
        0..60 => return "just now".into(),
        60..3_600 => (secs / 60, "minute"),
        3_600..172_800 => (secs / 3_600, "hour"),
        _ => (secs / 86_400, "day"),
    };
    format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" })
}

fn files(n: u64) -> String {
    format!("{n} file{}", if n == 1 { "" } else { "s" })
}

/// Under a label's text.
const INDENT: &str = "              ";

/// The lines `jkbase backup` prints. Pure, so the tests pin the wording.
fn render(s: &BackupSummary, now: u64) -> Vec<String> {
    let id = printable(&s.project_id);
    let mut out = Vec::new();
    if s.on {
        out.push(format!("Backups of '{id}' off the server:"));
    } else {
        out.push(format!("Backups of '{id}' off the server: OFF."));
        let copied = |i: &BackedUp| i.nightly.is_some() || i.hourly.is_some();
        let lost = match s.items.iter().any(copied) {
            true => "what changed since the copies below is on its disks alone",
            false => "if its disks are lost, so is this project's data",
        };
        out.push(format!(
            "  This server doesn't send backups anywhere: {lost}. Only the platform operator can \
             turn them on."
        ));
    }
    for item in &s.items {
        copies(item, s.on, now, &mut out);
    }
    if s.on && s.items.is_empty() {
        out.push("  Copies:     none: the project has no object store or database to copy".into());
    }
    if s.on && !s.not_covered.is_empty() {
        let kinds = s.not_covered.iter().map(|k| match k.as_str() {
            "mail" => "mailboxes".to_string(),
            "disk" => "data disks".to_string(),
            other => printable(other),
        });
        out.push(format!(
            "  NOT copied: {}: if the project has any, they are in no backup off this server",
            kinds.collect::<Vec<_>>().join(", ")
        ));
    }
    if let Some(l) = &s.limit {
        let why = s.files.as_ref().and_then(|f| f.why);
        limit(l, why == Some(WaitingWhy::LimitReached), now, &mut out);
    }
    if s.on {
        match &s.files {
            Some(f) => {
                let last = s.items.iter().find(|i| i.kind == "files").and_then(newest);
                waiting(f, last, now, &mut out);
            }
            None => out.push(
                "  Waiting:    unknown: the files' figures could not be read, so files may wait, \
                 or be in no copy yet"
                    .into(),
            ),
        }
    }
    out
}

/// The time of the newest data among an item's good copies.
fn newest(item: &BackedUp) -> Option<u64> {
    let copies = [item.nightly, item.hourly].into_iter().flatten();
    copies.map(|c| c.data_unix).max()
}

/// `held_back`: a file waits because of the limit.
fn limit(l: &BackupLimit, held_back: bool, now: u64, out: &mut Vec<String>) {
    out.push(format!(
        "  Limit:      {}% used by all projects of the account together: {} of {}, {} of {}",
        l.used_percent,
        b(l.used_bytes),
        b(l.limit_bytes),
        l.used_files,
        files(l.limit_files),
    ));
    if l.replaced_bytes > 0 {
        out.push(format!(
            "{INDENT}({} of it copies of files since overwritten or deleted, which count until \
             they expire)",
            b(l.replaced_bytes)
        ));
    }
    if !l.full {
        return;
    }
    if held_back {
        let since = l.full_since_unix.map(|t| format!(" {}", ago(t, now)));
        out.push(format!(
            "{INDENT}REACHED{}: new and changed files are not sent until older copies expire or \
             it is raised",
            since.unwrap_or_default()
        ));
    } else {
        out.push(format!(
            "{INDENT}No room is left: the next new or changed file will wait until older copies \
             expire or it is raised"
        ));
    }
}

fn copies(item: &BackedUp, on: bool, now: u64, out: &mut Vec<String>) {
    let label = match item.kind.as_str() {
        "files" => "Files:".into(),
        "database" => "Database:".into(),
        "mail" => "Mail:".into(),
        "disk" => "Data disk:".into(),
        other => format!("{}:", printable(other)),
    };
    let copy = |c: &CopyTimes| {
        let checked = match c.checked_unix {
            Some(_) => "checked and good",
            None => "not checked yet",
        };
        format!("as of {} ({checked})", ago(c.data_unix, now))
    };
    let mut line = match (&item.nightly, &item.hourly) {
        (None, None) => match item.since_unix {
            Some(t) => format!("NO good copy yet, first due {}", ago(t, now)),
            None => "NO copy yet".into(),
        },
        (Some(n), None) => format!("last copy {}", copy(n)),
        (None, Some(h)) => format!("no good nightly copy yet; hourly {}", copy(h)),
        (Some(n), Some(h)) => format!("last copy {}; hourly {}", copy(n), copy(h)),
    };
    if item.newer_copy_bad {
        line.push_str("; a NEWER copy was checked and found bad");
    }
    out.push(format!("  {label:<11} {line}"));
    if on && item.late {
        out.push(format!(
            "{INDENT}LATE: no nightly copy was finished in the last two days"
        ));
    }
}

/// After saying which files the server can't read.
const UNREAD: &str = "What it can't read may be damaged or lost there, and no backup has it as it \
    is now. It keeps trying; uploading a file again replaces it.";

/// How the files stand, `last` being the time of the last good copy's data.
fn waiting(f: &FilesWaiting, last: Option<u64>, now: u64, out: &mut Vec<String>) {
    if f.copy == LastCopy::NoStore {
        return; // no files, so none to wait
    }
    let restored = last.map_or("as that copy has them".into(), |t| {
        format!("as they were {}", ago(t, now))
    });
    let slow = f.slow_pending_files + f.slow_files > 0;
    let but_slow = if slow {
        " but those for the slow tier"
    } else {
        ""
    };
    if f.files == 0 {
        out.push(match f.copy {
            LastCopy::Current => format!(
                "  Waiting:    no files{but_slow}; the last copy has every {}one as it is now",
                if slow { "other " } else { "" }
            ),
            _ => format!(
                "  Waiting:    no files{but_slow}; all {}were sent",
                if slow { "others " } else { "" }
            ),
        });
    } else {
        let since = f
            .since_unix
            .map(|t| format!(", the longest since {}", ago(t, now)))
            .unwrap_or_default();
        out.push(format!(
            "  Waiting:    {} ({}) not sent yet as they are now{since}",
            files(f.files),
            b(f.bytes)
        ));
        out.push(format!(
            "{INDENT}{}",
            match f.why {
                Some(WaitingWhy::Queued) => "They wait their turn.",
                Some(WaitingWhy::LimitReached) =>
                    "The next one doesn't fit in what is left of the account's backup limit: they \
                     wait until older copies expire or it is raised.",
                Some(WaitingWhy::KeyPending) =>
                    "The project's encryption key is being secured first; they go after that.",
                Some(WaitingWhy::SendingFailing) =>
                    "Sending them is FAILING; the server keeps trying.",
                Some(WaitingWhy::Unreadable) => "The server CAN'T READ them from its own disk.",
                Some(WaitingWhy::Unknown) | None =>
                    "The server gives a reason this version of jkbase doesn't know.",
            }
        ));
        if f.unreadable_files > 0 {
            if f.why != Some(WaitingWhy::Unreadable) {
                out.push(format!(
                    "{INDENT}But {} of them the server CAN'T READ from its own disk.",
                    f.unreadable_files
                ));
            }
            out.push(format!("{INDENT}{UNREAD}"));
        }
        out.push(format!("{INDENT}List them with `jkbase backup --files`."));
    }
    // A file sent can be restored only once a copy names it.
    match f.copy {
        LastCopy::Missing => out.push(format!(
            "{INDENT}NO file can be restored until there is a good copy, sent or not."
        )),
        LastCopy::Behind => out.push(format!(
            "{INDENT}Files changed since the last good copy are not in it: until the next one, a \
             restore brings files back {restored}."
        )),
        LastCopy::Current if f.files > 0 => out.push(format!(
            "{INDENT}A restore brings files back {restored}, without those."
        )),
        LastCopy::Unknown => out.push(format!(
            "{INDENT}Whether the last copy has every change, this version of jkbase can't tell."
        )),
        LastCopy::Current | LastCopy::NoStore => {}
    }
    if f.slow_pending_files > 0 {
        out.push(format!(
            "  Slow tier:  {} ({}) still to be moved there, and in no backup until they are",
            files(f.slow_pending_files),
            b(f.slow_pending_bytes)
        ));
    }
    if f.slow_files > 0 {
        out.push(format!(
            "  Slow tier:  {} ({}) kept there: off this server, but in that one place only",
            files(f.slow_files),
            b(f.slow_bytes)
        ));
    }
}

/// The lines `jkbase backup --files` prints.
/// `more`: it goes on from an earlier page.
fn render_files(page: &WaitingFilesPage, more: bool, now: u64) -> Vec<String> {
    if !page.on {
        return vec![
            "Backups off the server are OFF: no file is sent. `jkbase backup` shows any earlier \
             copies."
                .into(),
        ];
    }
    if page.files.is_empty() {
        let more = if more { "more " } else { "" };
        return vec![format!(
            "No {more}files wait to be sent. `jkbase backup` tells whether a copy has them all."
        )];
    }
    let mut out = Vec::new();
    for f in &page.files {
        let since = f.since_unix.map_or("unknown".into(), |t| ago(t, now));
        let older = match f.older_sent {
            true => "an older version was sent",
            false => "no version was sent",
        };
        let unreadable = match f.unreadable {
            true => "; the server CAN'T READ it from its own disk: uploading it again replaces it",
            false => "",
        };
        out.push(format!(
            "{}/{}  {}  waiting since {since}; {older}{unreadable}",
            printable(&f.bucket),
            printable(&f.key),
            b(f.bytes)
        ));
    }
    if let Some(next) = &page.next {
        out.push(format!(
            "More: jkbase backup --files --after {}",
            printable(next)
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use jkbase_common::backup::{BackupLimit, WaitingFile};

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
            "But 2 of them the server CAN'T READ from its own disk.",
            "no backup has it as it is now",
        ] {
            assert!(out.contains(want), "{want}: {out}");
        }
        let f = s.files.as_mut().unwrap();
        (f.unreadable_files, f.why) = (3, Some(WaitingWhy::Unreadable));
        let out = text(&s);
        for want in [
            "The server CAN'T READ them from its own disk.",
            "no backup has it as it is now",
        ] {
            assert!(out.contains(want), "{want}: {out}");
        }
        assert!(!out.contains("turn") && !out.contains("But"), "{out}");

        let mut p = page();
        p.files[0].unreadable = true;
        assert!(render_files(&p, false, NOW)[0].contains("was sent; the server CAN'T READ it"));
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
                out.contains(
                    "no files but those for the slow tier; the last copy has every other one"
                ),
                "{out}"
            );
        }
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
}
