//! The lines on a project's mailboxes in the nightly copies: in `jkbase backup` for their owner, in the
//! operator's list of mail planes. Design: docs/disk-backups-design.md, "Mail disks".
//!
//! **What would be lost with the server's disk is said for the state there is**, from the last copy's own
//! time and never as the usual "up to a day": that is true only while copies are made. A checked copy is
//! never called good without how far the check went.

use super::backup::ago;
use jkbase_common::backup::printable;
use jkbase_common::mail_backup::{CheckedCopy, MailBackup, MailBackupState as State};

/// Without indent, how the copies stand first.
pub(super) fn lines(m: &MailBackup, now: u64) -> Vec<String> {
    let mut out = vec![stand(m, now)];
    if m.state == State::Unreadable {
        out.push(
            "What would be lost with the server's disk can't be told: take it that all mail would"
                .into(),
        );
        return out;
    }
    if m.newer_copy_bad {
        out.push("The NEWEST copy was checked and found bad".into());
    }
    out.push(lost(m, now));
    match &m.last_checked {
        Some(c) => checked(m, c, now, &mut out),
        None if m.last_copy.is_some() => out.push(
            "No copy was checked yet: whether one can be read isn't known, and if none can, all mail is lost"
                .into(),
        ),
        None => {}
    }
    if m.state == State::Off {
        return out;
    }
    if m.late {
        out.push("LATE: no nightly copy was finished in the last two days".into());
    }
    if let Some((at, why)) = m.last_attempt.and_then(|a| Some((a.at_unix, a.failed?))) {
        out.push(format!(
            "The last try, {}, failed: {}",
            ago(at, now),
            why.text()
        ));
    }
    out
}

fn stand(m: &MailBackup, now: u64) -> String {
    let last = m.last_copy.map(|c| {
        let checked = match c.checked_unix {
            Some(_) => "checked",
            None => "not checked yet",
        };
        format!("last copy as of {} ({checked})", ago(c.data_unix, now))
    });
    let none = || match m.since_unix {
        Some(t) => format!("NO good copy yet, first due {}", ago(t, now)),
        None => "NO copy yet".into(),
    };
    match m.state {
        State::Off => format!("copies are OFF; {}", last.unwrap_or("there is none".into())),
        State::TooBig => format!(
            "TOO BIG to copy: more is stored than the server can copy, so no new copy is made; {}",
            last.unwrap_or("there is none".into())
        ),
        State::OnHold => format!(
            "ON HOLD: no new copy is made until the restore or the upgrade of the mail disk is finished; {}",
            last.unwrap_or("there is none".into())
        ),
        State::Unreadable => "UNKNOWN: the server can't read its own records of the copies".into(),
        State::Unknown => format!(
            "in a state this program doesn't know (`jkbase upgrade`); {}",
            last.unwrap_or("no copy is named".into())
        ),
        State::NoCopy | State::Copied => last.unwrap_or_else(none),
    }
}

fn lost(m: &MailBackup, now: u64) -> String {
    let Some(c) = m.last_copy else {
        return "If the server's disk is lost, ALL mail is lost with it".into();
    };
    let next = match m.state {
        State::Copied => ". A new copy is due once a day",
        _ => "",
    };
    format!(
        "If the server's disk is lost, all mail since that copy ({}) is lost with it{next}",
        ago(c.data_unix, now)
    )
}

/// How far the last check went, and what is lost if a copy after it turns out unreadable.
fn checked(m: &MailBackup, c: &CheckedCopy, now: u64, out: &mut Vec<String>) {
    const PARTS: [(&str, &str); 4] = [
        ("mail", "letters"),
        ("calendars", "calendars"),
        ("contacts", "contacts"),
        ("files", "files"),
    ];
    let word = |code: &String| {
        let known = PARTS.iter().find(|(p, _)| p == code);
        known.map_or_else(|| printable(code), |(_, w)| w.to_string())
    };
    let read: Vec<_> = c.read.iter().map(word).collect();
    let not = PARTS.iter().filter(|(p, _)| !c.read.iter().any(|r| r == p));
    let not: Vec<_> = not.map(|(_, w)| *w).collect();
    let when = c.copy.checked_unix;
    let mut line = format!(
        "Checked{}: the copy as of {}. Looked through in it: {}",
        when.map_or("".into(), |t| format!(" {}", ago(t, now))),
        ago(c.copy.data_unix, now),
        read.join(", ")
    );
    if !not.is_empty() {
        line.push_str(&format!("; not checked: {}", not.join(", ")));
    }
    let many: Vec<_> = read
        .iter()
        .filter(|r| *r == "letters" || *r == "files")
        .collect();
    if !many.is_empty() {
        let many: Vec<_> = many.iter().map(|r| r.as_str()).collect();
        let many = many.join(" and ");
        line.push_str(&format!(
            ". Of many {many} perhaps only a sample was opened"
        ));
    }
    out.push(line);
    match c.newest_may_be_missing {
        Some(true) => out.push(
            "The newest changes may be missing from it, amount unknown: its log ends in the middle of a write"
                .into(),
        ),
        Some(false) => {}
        None => out.push("Whether the newest changes are all in it isn't known".into()),
    }
    if m.last_copy.is_some_and(|l| l.checked_unix.is_none()) {
        out.push(format!(
            "The last copy isn't checked: if it can't be read, all mail since the checked one ({}) is lost",
            ago(c.copy.data_unix, now)
        ));
    }
}

#[cfg(test)]
#[path = "backup_mail_tests.rs"]
mod tests;
