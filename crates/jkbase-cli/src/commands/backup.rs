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
    BAD_DISK_COPY, BackedUp, BackupLimit, BackupSummary, CopyTimes, FilesWaiting, LastCopy,
    WaitingFilesPage, WaitingWhy, printable,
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

pub(super) async fn fetch(
    req: reqwest::RequestBuilder,
    project_id: &str,
) -> anyhow::Result<Vec<u8>> {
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
pub(super) fn ascii_json(body: &[u8]) -> anyhow::Result<String> {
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
pub(super) fn ago(t: u64, now: u64) -> String {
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
pub(super) const INDENT: &str = "              ";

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
    if let Some(d) = &s.disk {
        out.extend(super::backup_disk::section(d, now));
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

/// What of a mail copy was checked, and what no copy can save.
fn mail(item: &BackedUp, now: u64, out: &mut Vec<String>) {
    const PARTS: [(&str, &str); 4] = [
        ("mail", "letters"),
        ("calendars", "calendars"),
        ("contacts", "contacts"),
        ("files", "files"),
    ];
    match &item.last_checked {
        Some(c) => {
            let word = |code: &String| {
                let known = PARTS.iter().find(|(p, _)| p == code);
                known.map_or_else(|| printable(code), |(_, w)| w.to_string())
            };
            let read: Vec<_> = c.read.iter().map(word).collect();
            let not = PARTS.iter().filter(|(p, _)| !c.read.iter().any(|r| r == p));
            let not: Vec<_> = not.map(|(_, w)| *w).collect();
            let when = c
                .copy
                .checked_unix
                .map_or("".into(), |t| format!(" {}", ago(t, now)));
            let mut line = format!(
                "{INDENT}Checked{when}: the copy as of {}. Opened and read in it: {}",
                ago(c.copy.data_unix, now),
                read.join(", ")
            );
            if !not.is_empty() {
                line.push_str(&format!("; not checked: {}", not.join(", ")));
            }
            out.push(line);
            match c.newest_may_be_missing {
                Some(true) => out.push(format!(
                    "{INDENT}The newest changes may be missing from it, amount unknown: its log ends in the \
                     middle of a write"
                )),
                Some(false) => {}
                None => out.push(format!(
                    "{INDENT}Whether the newest changes are all in it isn't known"
                )),
            }
        }
        None if item.nightly.is_some() => out.push(format!(
            "{INDENT}Copied, but no copy was checked yet: whether one can be read isn't known"
        )),
        None => {}
    }
    out.push(format!(
        "{INDENT}Copied once a day: if the server's disk is lost, up to a day of mail is lost with it"
    ));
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
            // How far is said below, not "good".
            Some(_) if item.kind == "mail" => "checked",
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
    if item.kind == "mail" {
        mail(item, now, out);
    }
    if item.newer_copy_bad && item.kind == "disk" {
        out.push(format!("{INDENT}{BAD_DISK_COPY}"));
    }
    if on && item.late {
        out.push(format!(
            "{INDENT}LATE: no nightly copy was finished in the last two days"
        ));
        if let Some(o) = &item.out_of_time {
            out.push(format!(
                "{INDENT}{} begun and DIDN'T FINISH within the time a copy has: the project had {}",
                match o.copies {
                    1 => "One was".into(),
                    n => format!("{n} were"),
                },
                files(o.files)
            ));
        }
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
                Some(WaitingWhy::Unreadable) =>
                    "The server CAN'T READ them from its own disk as they were stored.",
                Some(WaitingWhy::Unknown) | None =>
                    "The server gives a reason this version of jkbase doesn't know.",
            }
        ));
        if f.unreadable_files > 0 {
            if f.why != Some(WaitingWhy::Unreadable) {
                out.push(format!(
                    "{INDENT}But {} of them the server CAN'T READ from its own disk as they were stored.",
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
        let unreadable = match (f.unreadable, f.altered) {
            (_, true) => {
                "; its bytes on the server's own disk are NOT THOSE STORED: uploading it again \
                 replaces it"
            }
            (true, false) => {
                "; the server CAN'T READ it from its own disk: uploading it again replaces it"
            }
            (false, false) => "",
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
#[path = "backup_tests.rs"]
mod tests;
