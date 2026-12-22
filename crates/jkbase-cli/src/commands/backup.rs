//! `jkbase backup`: when the project was last backed up off the server, how much of the
//! account's limit that uses, and whether files wait to be, and why. `--files` lists those.
//!
//! The server decides what to tell (`GET /projects/{id}/backup`); this only formats. Bucket and
//! key names are printed escaped ([`printable`]): whoever may upload to a project must not get
//! to drive its owner's terminal.

use super::resolve_project_id;
use jkbase_common::backup::{
    BackedUp, BackupSummary, CopyTimes, FilesWaiting, WaitingFilesPage, WaitingWhy, printable,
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
            let s: BackupSummary = fetch(client.get(url), &project_id).await?;
            if json { as_json(&s)? } else { render(&s, now) }
        }
        Some(list) => {
            let mut req = client
                .get(format!("{url}/waiting"))
                .query(&[("limit", list.limit)]);
            if let Some(after) = list.after {
                req = req.query(&[("cursor", after)]);
            }
            let page: WaitingFilesPage = fetch(req, &project_id).await?;
            if json {
                as_json(&page)?
            } else {
                render_files(&page, now)
            }
        }
    };
    for line in lines {
        println!("{line}");
    }
    Ok(())
}

async fn fetch<T: serde::de::DeserializeOwned>(
    req: reqwest::RequestBuilder,
    project_id: &str,
) -> anyhow::Result<T> {
    let resp = req.send().await?;
    match resp.status() {
        reqwest::StatusCode::NOT_FOUND => anyhow::bail!(
            "project '{project_id}' not found (or the server is too old to tell of backups)"
        ),
        reqwest::StatusCode::BAD_REQUEST => {
            anyhow::bail!("the server doesn't know that --after value; start again without it")
        }
        s if !s.is_success() => anyhow::bail!("failed to fetch the backup state ({s})"),
        _ => Ok(resp.json().await?),
    }
}

/// `v` as JSON in ASCII alone: `printable` for those who parse it.
fn as_json(v: &impl serde::Serialize) -> anyhow::Result<Vec<String>> {
    let mut out = String::new();
    for c in serde_json::to_string_pretty(v)?.chars() {
        if c.is_ascii() && c != '\x7f' {
            out.push(c);
        } else {
            // Only ever inside a string, where a pair of escapes is one character.
            for unit in c.encode_utf16(&mut [0; 2]) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    Ok(vec![out])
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

/// The lines `jkbase backup` prints. Pure, so the tests pin the wording.
fn render(s: &BackupSummary, now: u64) -> Vec<String> {
    let id = printable(&s.project_id);
    let mut out = Vec::new();
    if s.on {
        out.push(format!("Backups of '{id}' off the server:"));
    } else {
        out.push(format!("Backups of '{id}' off the server: OFF."));
        out.push(
            "  This server doesn't send backups anywhere: if its disks are lost, so is this \
             project's data. Only the platform operator can turn them on."
                .into(),
        );
    }
    for item in &s.items {
        copies(item, now, &mut out);
    }
    if s.on && s.items.is_empty() {
        out.push("  Copies:     NONE yet: nothing of this project is in the backups so far".into());
    }
    if let Some(l) = &s.limit {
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
                "              ({} of it copies of files since overwritten or deleted, which \
                 count until they expire)",
                b(l.replaced_bytes)
            ));
        }
        if let Some(t) = l.full_since_unix {
            out.push(format!(
                "              REACHED {}: new and changed files are not backed up until older \
                 copies expire",
                ago(t, now)
            ));
        }
    }
    if s.on {
        match &s.files {
            Some(f) => waiting(f, now, &mut out),
            None => out.push("  Waiting:    unknown (the files' figures could not be read)".into()),
        }
    }
    out
}

fn copies(item: &BackedUp, now: u64, out: &mut Vec<String>) {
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
        (None, None) => format!("NO good copy yet, first due {}", ago(item.since_unix, now)),
        (Some(n), None) => format!("last copy {}", copy(n)),
        (None, Some(h)) => format!("no nightly copy yet; hourly {}", copy(h)),
        (Some(n), Some(h)) => format!("last copy {}; hourly {}", copy(n), copy(h)),
    };
    if item.newer_copy_bad {
        line.push_str("; a NEWER copy was checked and found bad");
    }
    out.push(format!("  {label:<11} {line}"));
}

fn waiting(f: &FilesWaiting, now: u64, out: &mut Vec<String>) {
    if f.files == 0 {
        out.push("  Waiting:    no files; every one is backed up as it is now".into());
        if f.slow_pending_files > 0 {
            out.pop();
            out.push("  Waiting:    no files but those for the slow tier".into());
        }
    } else {
        let since = f
            .since_unix
            .map(|t| format!(", the longest since {}", ago(t, now)))
            .unwrap_or_default();
        out.push(format!(
            "  Waiting:    {} ({}) not backed up as they are now{since}",
            files(f.files),
            b(f.bytes)
        ));
        out.push(format!(
            "              {}",
            match f.why {
                Some(WaitingWhy::Queued) => "They are queued; nothing holds them up.",
                Some(WaitingWhy::LimitReached) =>
                    "The account's backup limit is reached: they wait until older copies expire.",
                Some(WaitingWhy::KeyPending) =>
                    "The project's encryption key is being secured first; they go after that.",
                Some(WaitingWhy::SendingFailing) =>
                    "Sending them is FAILING; the server keeps trying.",
                Some(WaitingWhy::Unknown) | None =>
                    "The server gives a reason this version of jkbase doesn't know.",
            }
        ));
        out.push("              List them with `jkbase backup --files`.".into());
    }
    if f.slow_pending_files > 0 {
        out.push(format!(
            "  Slow tier:  {} ({}) still to be moved there, and in no backup until they are",
            files(f.slow_pending_files),
            b(f.slow_pending_bytes)
        ));
    }
}

/// The lines `jkbase backup --files` prints.
fn render_files(page: &WaitingFilesPage, now: u64) -> Vec<String> {
    if !page.on {
        return vec![
            "Backups off the server are OFF: no file of this project is backed up.".into(),
        ];
    }
    if page.files.is_empty() {
        return vec!["No files wait to be backed up.".into()];
    }
    let mut out = Vec::new();
    for f in &page.files {
        let since = f.since_unix.map_or("unknown".into(), |t| ago(t, now));
        let older = match f.older_backed_up {
            true => "an older version is backed up",
            false => "no version is backed up",
        };
        out.push(format!(
            "{}/{}  {}  waiting since {since}; {older}",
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
                since_unix: NOW - 90 * HOUR,
                nightly: Some(CopyTimes {
                    data_unix: NOW - 9 * HOUR,
                    finished_unix: NOW - 8 * HOUR,
                    checked_unix: Some(NOW - HOUR),
                }),
                hourly: None,
                newer_copy_bad: false,
            }],
            limit: Some(BackupLimit {
                used_bytes: 850_000_000,
                used_files: 12,
                replaced_bytes: 0,
                limit_bytes: 1_000_000_000,
                limit_files: 2_000,
                used_percent: 85,
                full_since_unix: None,
            }),
            files: Some(FilesWaiting::default()),
        }
    }

    #[test]
    fn a_backed_up_project_reads_so() {
        let out = render(&summary(), NOW);
        assert_eq!(
            out,
            [
                "Backups of 'app' off the server:",
                "  Files:      last copy as of 9 hours ago (checked and good)",
                "  Limit:      85% used by all projects of the account together: 850.00 MB of \
                 1.00 GB, 12 of 2000 files",
                "  Waiting:    no files; every one is backed up as it is now",
            ]
        );
    }

    /// Off is said first and plainly, whatever copies are left from before.
    #[test]
    fn off_says_nothing_is_sent() {
        let mut s = summary();
        (s.on, s.limit, s.files) = (false, None, None);
        let out = render(&s, NOW);
        assert!(out[0].ends_with("OFF."), "{out:?}");
        assert!(out[1].contains("doesn't send backups anywhere"));
        assert_eq!(out.len(), 3, "{out:?}");
        assert!(out[2].contains("last copy"));
    }

    #[test]
    fn waiting_files_say_how_many_since_when_and_why() {
        let mut s = summary();
        s.items[0].nightly = None;
        s.limit.as_mut().unwrap().full_since_unix = Some(NOW - 50 * HOUR);
        s.limit.as_mut().unwrap().replaced_bytes = 5_000;
        s.files = Some(FilesWaiting {
            files: 1,
            bytes: 2_000,
            since_unix: Some(NOW - 60),
            why: Some(WaitingWhy::LimitReached),
            slow_pending_files: 3,
            slow_pending_bytes: 9_000,
        });
        let out = render(&s, NOW).join("\n");
        for want in [
            "NO good copy yet, first due 3 days ago",
            "5.00 kB of it copies of files since overwritten",
            "REACHED 2 days ago",
            "1 file (2.00 kB) not backed up as they are now, the longest since 1 minute ago",
            "limit is reached: they wait",
            "3 files (9.00 kB) still to be moved there",
        ] {
            assert!(out.contains(want), "{want}: {out}");
        }
        for (why, want) in [
            (WaitingWhy::Queued, "nothing holds them up"),
            (WaitingWhy::KeyPending, "encryption key"),
            (WaitingWhy::SendingFailing, "FAILING"),
            (WaitingWhy::Unknown, "doesn't know"),
        ] {
            s.files.as_mut().unwrap().why = Some(why);
            assert!(render(&s, NOW).join("\n").contains(want), "{why:?}");
        }
    }

    /// Neither figures that couldn't be read nor slow files still to move read as "all backed
    /// up", and a bad newer copy isn't kept quiet.
    #[test]
    fn nothing_unsaid_reads_as_backed_up() {
        let mut s = summary();
        s.files.as_mut().unwrap().slow_pending_files = 1;
        s.items[0].newer_copy_bad = true;
        let out = render(&s, NOW).join("\n");
        assert!(!out.contains("every one is backed up"), "{out}");
        assert!(out.contains("found bad"), "{out}");
        s.files = None;
        let out = render(&s, NOW).join("\n");
        assert!(out.contains("Waiting:    unknown"), "{out}");
        s.items.clear();
        let out = render(&s, NOW).join("\n");
        assert!(out.contains("NONE yet"), "{out}");
    }

    fn page() -> WaitingFilesPage {
        WaitingFilesPage {
            on: true,
            files: vec![WaitingFile {
                bucket: "pics".into(),
                key: "a\x1b[2J\n\u{202e}\u{1f600}é".into(),
                bytes: 5,
                since_unix: None,
                older_backed_up: true,
            }],
            next: Some("ab12".into()),
        }
    }

    /// A key can't act on the terminal, in either form, and JSON gives it back whole.
    #[test]
    fn names_are_listed_without_acting_on_the_terminal() {
        let out = render_files(&page(), NOW);
        assert_eq!(
            out,
            [
                "pics/a\\u{1b}[2J\\n\\u{202e}\u{1f600}é  5 B  waiting since unknown; an older \
                 version is backed up",
                "More: jkbase backup --files --after ab12",
            ]
        );
        let json = as_json(&page()).unwrap().join("\n");
        assert!(
            json.chars()
                .all(|c| c == '\n' || c == ' ' || c.is_ascii_graphic())
        );
        let back: WaitingFilesPage = serde_json::from_str(&json).unwrap();
        assert_eq!(back, page());
    }

    #[test]
    fn an_empty_list_and_off_are_told_apart() {
        let mut p = page();
        p.files.clear();
        assert_eq!(render_files(&p, NOW), ["No files wait to be backed up."]);
        p.on = false;
        assert!(render_files(&p, NOW)[0].contains("OFF"));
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
