//! What a mailbox is told when its letters were exported (docs/managed-mailboxes-design.md §8.5):
//! whoever reads the mailbox may not be who runs the project, and must be able to know.

use super::letter_notice_text::{day, letter};
use crate::store::MailboxExport;

/// The letter, the same each time: the mail program drops the second of one that comes twice.
/// `None` if the mailbox's address has no domain.
pub fn export_notice(e: &MailboxExport) -> Option<Vec<u8>> {
    let at = e.ended_unix.unwrap_or(e.asked_unix);
    let paragraphs = [
        format!(
            "The letters in your mailbox {} were copied into an archive on {}.",
            e.address,
            day(at)
        ),
        "Whoever runs the project that your mailbox belongs to asked for it, and can read the \
         archive. Nothing in your mailbox was changed."
            .into(),
        "Your calendars and contacts aren't in the archive.".into(),
        "If you didn't expect this, ask whoever gave you the mailbox.".into(),
    ];
    let subject = "Your letters were copied into an archive";
    letter(&e.id, at, &e.address, subject, &paragraphs)
}

#[cfg(test)]
#[path = "export_notice_tests.rs"]
mod tests;
