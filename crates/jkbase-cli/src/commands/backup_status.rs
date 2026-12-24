//! `jkbase backup-status`, for the platform's operator: how all backups off the server stand
//! (`GET /backup/status`). The alerts come first: they are what the check outside the server is
//! told. What the keeper and the server wrote is printed escaped, an email line by line.

use super::backup::{ago, ascii_json};
use jkbase_common::backup::printable;
use jkbase_common::backup_status::{BackupStatus, Problem, ProblemKind, Stored, Went};
use jkbase_common::slow_tier::fmt_decimal_bytes as b;

pub(super) async fn run_backup_status(
    json: bool,
    admin_token: String,
    api: String,
) -> anyhow::Result<()> {
    // The route is behind the login as well as the admin token.
    let resp = super::auth_client()?
        .get(format!("{api}/backup/status"))
        .header("X-Admin-Token", admin_token)
        .send()
        .await?;
    match resp.status() {
        reqwest::StatusCode::NOT_FOUND => anyhow::bail!(
            "no answer: not the admin token, or the server sends no backups anywhere (or is too \
             old to tell)"
        ),
        s if !s.is_success() => anyhow::bail!("failed to fetch the backup status ({s})"),
        _ => {}
    }
    let body = resp.bytes().await?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    if json {
        println!("{}", ascii_json(&body)?);
    } else {
        for line in render(&serde_json::from_slice(&body)?, now) {
            println!("{line}");
        }
    }
    Ok(())
}

fn at(t: Option<u64>, now: u64) -> String {
    match t {
        Some(t) if t <= now => ago(t, now),
        Some(_) => "at a time still to come".into(),
        None => "never".into(),
    }
}

fn stored(name: &str, s: Option<Stored>) -> String {
    match s {
        Some(s) => format!(
            "  {name}: {} copies, {} files, {}",
            s.copies,
            s.files,
            b(s.bytes)
        ),
        None => format!("  {name}: unknown, the keeper couldn't list everything"),
    }
}

fn went(name: &str, w: Went) -> Option<String> {
    let Went {
        copies,
        files,
        others,
    } = w;
    (!w.is_none()).then(|| format!("{name} {copies} copies, {files} files, {others} others"))
}

fn what(kind: ProblemKind) -> &'static str {
    match kind {
        ProblemKind::NeverCopied => "never backed up",
        ProblemKind::NoNewCopy => "no new copy",
        ProblemKind::NoGoodCopy => "no good copy",
        ProblemKind::BadCopy => "last copy checked is BAD",
        ProblemKind::CopyGone => "newest copy is GONE from the provider",
        ProblemKind::CopyInDoubt => "newest copy may be gone from the provider, all or part",
        ProblemKind::CopiedAfterDelete => "deleted, but copies still arrive",
        ProblemKind::NotInCatalogue => "not in the server's catalogue",
        ProblemKind::Unreadable => "can't tell: see the server's log",
        ProblemKind::Unknown => "something this program is too old to name",
    }
}

/// An item the server's catalogue doesn't have, as `set_aside_items` takes it if it can.
fn unknown(p: &Problem) -> String {
    let (item, not) = (p.item.as_deref().unwrap_or("-"), what(p.what));
    match p.since_unix {
        Some(t) => format!("  {}@{t}  {not}, no copy arrives any more", printable(item)),
        None => format!("  {}  {not}, and copies still arrive", printable(item)),
    }
}

/// The lines printed. Pure, so the tests pin the wording.
fn render(s: &BackupStatus, now: u64) -> Vec<String> {
    let mut out = Vec::new();
    match (s.alerts.is_empty(), s.looked_unix) {
        (true, None) => out.push("The server started a moment ago and hasn't looked yet.".into()),
        (true, Some(_)) => out.push("Nothing needs a look.".into()),
        _ => out.push(format!("NEEDS A LOOK ({}):", s.alerts.len())),
    }
    out.extend(s.alerts.iter().map(|a| format!("  - {}", printable(a))));
    if s.looked_unix.is_none() {
        return out;
    }
    out.push(format!("Looked:         {}", at(s.looked_unix, now)));
    out.push(format!(
        "Control store:  sent {}",
        at(s.control_store_sent_unix, now)
    ));
    match (&s.last_report, s.reports_on) {
        (_, false) => out.push(
            "Keeper:         its reports are NOT read (no keeper_report_key in the backup config): \
             no copy is ever called good, and nobody is told if it stops"
                .into(),
        ),
        (None, true) => out.push("Keeper:         no report yet".into()),
        (Some(r), true) => {
            out.push(format!(
                "Keeper:         last report {}, taken in {}",
                at(Some(r.run_unix), now),
                at(Some(r.received_unix), now)
            ));
            out.push("Stored:".into());
            out.push(stored("nightly bucket", r.nightly));
            out.push(stored("hourly bucket", r.hourly));
            out.push(match r.deletion.as_str() {
                "on" => "Deleting:       on, nothing stops it".into(),
                "off" => "Deleting:       off, by the keeper's switch".into(),
                "blocked" => "Deleting:       STOPPED by:".into(),
                other => format!("Deleting:       {}", printable(other)),
            });
            out.extend(r.blocked_by.iter().map(|w| format!("  - {}", printable(w))));
            out.extend(went("Deleted:       ", r.gone));
            out.extend(went("May be deleted:", r.deleting));
            if !r.says.is_empty() || r.says_left_out > 0 {
                out.push("The keeper says:".into());
            }
            out.extend(r.says.iter().map(|w| format!("  - {}", printable(w))));
            if r.says_left_out > 0 {
                out.push(format!("  and {} more alerts", r.says_left_out));
            }
        }
    }
    for r in &s.refused {
        out.push(format!("Refused:        {}", printable(r)));
    }
    out.push(match s.problems.len() {
        0 => format!(
            "Things to back up: {}, with nothing known to be wrong",
            s.items
        ),
        _ => format!("Things to back up: {}. Not as they should be:", s.items),
    });
    for p in &s.problems {
        if p.what == ProblemKind::NotInCatalogue {
            out.push(unknown(p));
            continue;
        }
        let whose = p.project_id.as_deref().unwrap_or("-");
        let since = p
            .since_unix
            .map(|t| format!(", since {}", at(Some(t), now)));
        out.push(format!(
            "  {}  {}  {}{}",
            printable(whose),
            printable(&p.kind),
            what(p.what),
            since.unwrap_or_default()
        ));
    }
    if s.problems_left_out > 0 {
        out.push(format!("  and {} more", s.problems_left_out));
    }
    if s.set_aside > 0 {
        out.push(format!(
            "Set aside by the server's config, not in its catalogue: {}",
            s.set_aside
        ));
    }
    for d in &s.large_deletions {
        out.push(format!(
            "Large deletion, from the keeper's run {}: {}",
            at(Some(d.run_unix), now),
            printable(&d.subject)
        ));
        out.extend(d.body.lines().map(|l| format!("  | {}", printable(l))));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use jkbase_common::backup_status::{LargeDeletion, ReportSeen};

    const NOW: u64 = 1_800_000_000;

    fn stray(item: &str, since_unix: Option<u64>) -> Problem {
        Problem {
            what: ProblemKind::NotInCatalogue,
            project_id: None,
            kind: "unknown".into(),
            item: Some(item.into()),
            since_unix,
        }
    }

    #[test]
    fn it_says_what_is_wrong_first_and_what_stops_deleting() {
        let held = Stored {
            copies: 3,
            files: 40,
            bytes: 5_000_000,
        };
        let s = BackupStatus {
            looked_unix: Some(NOW - 60),
            reports_on: true,
            last_report: Some(ReportSeen {
                run_unix: NOW - 7_200,
                received_unix: NOW - 3_600,
                deletion: "blocked".into(),
                blocked_by: vec!["a listing was cut off\x1b[2J".into()],
                nightly: Some(held),
                hourly: None,
                says: vec!["12 names no program of ours writes\x1b".into()],
                says_left_out: 3,
                gone: Went {
                    copies: 7,
                    files: 8,
                    others: 9,
                },
                deleting: Went::default(),
            }),
            items: 9,
            problems: vec![
                Problem {
                    what: ProblemKind::NoGoodCopy,
                    project_id: Some("shop".into()),
                    kind: "files".into(),
                    item: None,
                    since_unix: Some(NOW - 11 * 86_400),
                },
                stray("aa", Some(1_700_000_000)),
                stray("bb", None),
            ],
            problems_left_out: 4,
            set_aside: 6,
            large_deletions: vec![LargeDeletion {
                run_unix: NOW - 7_200,
                subject: "many".into(),
                body: "one\ntwo".into(),
            }],
            alerts: vec!["look here".into()],
            ..BackupStatus::default()
        };
        let all = render(&s, NOW);
        assert_eq!(all[..2], ["NEEDS A LOOK (1):", "  - look here"]);
        let text = all.join("\n");
        for want in [
            "sent never",
            "last report 2 hours ago, taken in 1 hour ago",
            "nightly bucket: 3 copies, 40 files, 5",
            "hourly bucket: unknown",
            "STOPPED by:\n  - a listing was cut off",
            "Deleted:        7 copies, 8 files, 9 others",
            "shop  files  no good copy, since 11 days ago",
            "and 4 more",
            "The keeper says:\n  - 12 names no program of ours writes",
            "and 3 more alerts",
            "  aa@1700000000  not in the server's catalogue, no copy arrives any more",
            "  bb  not in the server's catalogue, and copies still arrive",
            "not in its catalogue: 6",
            "  | one\n  | two",
        ] {
            assert!(text.contains(want), "{want}\n{text}");
        }
        assert!(!text.contains('\x1b') && !text.contains("May be deleted"));
    }

    /// A run cut off left only what it was about to do.
    #[test]
    fn it_says_what_may_have_been_deleted() {
        let deleting = Went {
            files: 2,
            ..Went::default()
        };
        let s = BackupStatus {
            looked_unix: Some(NOW),
            reports_on: true,
            last_report: Some(ReportSeen {
                deleting,
                ..ReportSeen::default()
            }),
            ..BackupStatus::default()
        };
        let text = render(&s, NOW).join("\n");
        assert!(text.contains("May be deleted: 0 copies, 2 files, 0 others"));
        assert!(!text.contains("Deleted:  "), "{text}");
    }

    /// All quiet without the keeper's key is not all well.
    #[test]
    fn it_says_when_no_reports_are_read_or_nobody_looked() {
        let mut s = BackupStatus::default();
        assert!(render(&s, NOW)[0].contains("hasn't looked yet"));
        s.looked_unix = Some(NOW);
        assert!(render(&s, NOW).join("\n").contains("NOT read"));
        s.reports_on = true;
        assert!(render(&s, NOW).join("\n").contains("no report yet"));
    }
}
