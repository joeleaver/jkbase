//! The mail disks a restore replaced: shown to the operator, and given up by name.

use super::mail_outbound::project_segment;
use super::mailbox::{date, text};
use super::mailbox_restored::{dropped_line, failure_line};
use super::{api_json, auth_client};
use jkbase_common::backup::printable;
use serde_json::Value;

/// What an operator's `plane` says of the restore of its disk, each line with its break before it.
pub(super) fn restore_lines(plane: &Value) -> String {
    let mut out = String::new();
    let restore = &plane["restore_unfinished"];
    if let Some(at) = date(&restore["restored_unix"]) {
        let taken = date(&restore["taken_unix"]).unwrap_or_else(|| "?".into());
        out += &format!(
            "\n    its mail server doesn't start: the disk was put back {at}, from a copy taken {taken}, \
             and the steps after that are outstanding (letters the copy still holds may have been sent \
             long ago)"
        );
        let more = [
            failure_line(&restore["failure"]),
            dropped_line(&restore["queue_dropped"]),
        ];
        for line in more.into_iter().flatten() {
            out += &format!("\n    {line}");
        }
    }
    for k in plane["kept_disks"].as_array().into_iter().flatten() {
        out += &format!(
            "\n    replaced disk, kept: {}  {} MiB",
            printable(text(k, "name")),
            k["mib"]
        );
    }
    out
}

/// Delete `disk` of `project`'s kept ones; what to tell.
pub(super) async fn give_up_disk(
    api: &str,
    token: &str,
    project: &str,
    disk: &str,
) -> anyhow::Result<String> {
    // Neither may lead to another path.
    let id = project_segment(project)?;
    let name = disk.strip_suffix(".img").map(project_segment);
    let Some(Ok(name)) = name else {
        anyhow::bail!(
            "'{disk}' is no name of a kept mail disk: `jkbase mail admin planes` shows them"
        );
    };
    let url = format!("{api}/admin/mail/planes/{id}/kept-disks/{name}.img");
    let req = auth_client()?.delete(url).header("X-Admin-Token", token);
    let v: Value = api_json(req.send().await?).await?;
    Ok(match v["deleted"] == true {
        true => format!("Deleted {disk} of {project}, for good."),
        false => format!("{project} has no {disk} (any more): nothing was deleted."),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_operator_sees_since_when_and_how_often_it_failed() {
        let p = json!({"restore_unfinished": {"restored_unix": 1, "taken_unix": 1,
            "failure": {"why": "x\u{1b}[2J", "first_unix": 1, "last_unix": 2, "times": 1},
            "queue_dropped": {"by": "op@p.example", "asked_unix": 3}}});
        let out = restore_lines(&p);
        assert!(
            out.contains("failed once since") && out.contains("x\\u{1b}[2J"),
            "{out}"
        );
        assert!(out.contains("given up by op@p.example"), "{out}");
    }

    #[test]
    fn the_operator_sees_why_it_is_down_and_what_is_kept() {
        assert_eq!(
            restore_lines(&json!({"project_id": "a"})),
            "",
            "an older server"
        );
        let p = json!({
            "restore_unfinished": {"restored_unix": 1_790_000_000, "taken_unix": 1_789_900_000},
            "kept_disks": [{"name": "mail-replaced-m-1.img", "mib": 512}],
        });
        let out = restore_lines(&p);
        assert!(
            out.contains("doesn't start") && out.contains("outstanding"),
            "{out}"
        );
        assert!(out.contains("mail-replaced-m-1.img  512 MiB"), "{out}");
    }
}
