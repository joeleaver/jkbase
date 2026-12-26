//! What a notice about a letter that failed says (docs/managed-mailboxes-design.md §6.3): plain text,
//! from `postmaster@` the writer's domain to the writer.
//!
//! **A stranger's server may have chosen some of the words**, and wants them to look like ours. So
//! they are one line of plain characters, marked as theirs, after everything we have to say; nothing
//! of theirs, nor of the letter, is in a header but the recipient's address.

use crate::store::{LetterFailure, LetterNotice};

/// Of a line; an address may be longer.
const WIDE: usize = 72;

/// The message, for the mailbox with the main address `to`. `None` if that has no domain.
///
/// The same each time, by its `Message-ID` too: the mail program drops the second of a notice that
/// comes twice.
pub(super) fn message(n: &LetterNotice, to: &str) -> Option<Vec<u8>> {
    let (subject, paragraphs) = match n.more {
        0 => one(n),
        _ => rest(n),
    };
    letter(&n.id, n.at_unix, to, &subject, &paragraphs)
}

/// A letter of ours to the mailbox `to`, in plain words and nobody else's. `id` makes it the same
/// one each time.
pub(super) fn letter(
    id: &str,
    at_unix: u64,
    to: &str,
    subject: &str,
    paragraphs: &[String],
) -> Option<Vec<u8>> {
    let (_, domain) = to.rsplit_once('@')?;
    let (to, domain) = (plain(to), plain(domain));
    let date = chrono::DateTime::from_timestamp(at_unix.try_into().ok()?, 0)?.to_rfc2822();
    let mut out = format!(
        "X-Jkbase-Auth: pass\r\n\
         Date: {date}\r\n\
         From: Mail delivery <postmaster@{domain}>\r\n\
         To: <{to}>\r\n\
         Subject: {subject}\r\n\
         Message-ID: <{}@{domain}>\r\n\
         Auto-Submitted: auto-replied\r\n\
         MIME-Version: 1.0\r\n\
         Content-Type: text/plain; charset=us-ascii\r\n\
         Content-Transfer-Encoding: 7bit\r\n",
        plain(id)
    );
    for p in paragraphs {
        out.push_str("\r\n");
        for line in wrapped(p) {
            out.push_str(&line);
            out.push_str("\r\n");
        }
    }
    Some(out.into_bytes())
}

fn one(n: &LetterNotice) -> (String, Vec<String>) {
    let to = plain(&n.recipient);
    let said = n.said.as_deref().map(plain);
    let (what, why) = match n.why {
        LetterFailure::NotSent => ("wasn't sent", not_sent(said.as_deref())),
        LetterFailure::Bounced => (
            "wasn't delivered",
            "The recipient's mail server refused it.".into(),
        ),
        LetterFailure::SentBack => (
            "probably wasn't delivered",
            "Something came back from the recipient's side. Mostly that means that the letter \
             couldn't be delivered, for example because the mailbox there is full. It may also be \
             an automatic reply, and the letter has arrived. We won't send it again."
                .into(),
        ),
        LetterFailure::Rejected => (
            "wasn't sent",
            "The service that sends our mail refused it. It does that with letters that seem to \
             carry a virus."
                .into(),
        ),
        LetterFailure::TakenOff => (
            "wasn't sent",
            "Letters to this address kept coming back, so we send it none for some days. Please \
             check the address."
                .into(),
        ),
        LetterFailure::Unsure | LetterFailure::Unknown => (
            "may not have been sent",
            "We can't tell what became of it. Please ask the recipient whether it has arrived."
                .into(),
        ),
    };
    let mut p = vec![
        format!("Your letter to {to} {what}."),
        why,
        format!(
            "You wrote it as {} on {}.",
            plain(&n.from),
            day(n.written_unix)
        ),
        "If you sent it to other people too, this is about this one recipient only.".into(),
    ];
    // Ours is in the sentence above.
    if let Some(said) = said.filter(|_| n.why != LetterFailure::NotSent) {
        p.push("What the other mail server said, in its own words:".into());
        p.push(said);
    }
    (format!("Your letter to {to} {what}"), p)
}

fn rest(n: &LetterNotice) -> (String, Vec<String>) {
    let many = match n.more {
        1 => "1 more letter".to_string(),
        n => format!("{n} more letters"),
    };
    let p = vec![
        format!("{many} of yours failed, counted by recipient."),
        "There were too many for a message about each. The people who look after your mail can see \
         them all in the project's mail log."
            .into(),
        format!(
            "The first was written on {}, and the last failed on {}.",
            day(n.written_unix),
            day(n.at_unix)
        ),
    ];
    (format!("{many} of yours failed"), p)
}

/// The words of the send log are the edge's and the gate's; a person needs others for some.
fn not_sent(why: Option<&str>) -> String {
    match why {
        Some("expired") => "It couldn't be sent for a whole day, so we stopped trying.".into(),
        Some("spool_body_lost") => {
            "We lost it before it was sent. That is our fault, and we are sorry.".into()
        }
        Some("MessageRejected") => "The service that sends our mail refused it.".into(),
        Some(why) => format!("The reason: {why}."),
        None => "We don't know the reason.".into(),
    }
}

pub(super) fn day(unix: u64) -> String {
    let t = i64::try_from(unix).ok();
    let t = t.and_then(|t| chrono::DateTime::from_timestamp(t, 0));
    t.map_or("an unknown day".into(), |t| {
        t.format("%-d %B %Y at %H:%M UTC").to_string()
    })
}

/// An address has nothing else in it, unless it is in a script of its own.
pub(super) fn plain(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            ' ' | '!'..='~' => c,
            _ => '?',
        })
        .collect()
}

pub(super) fn wrapped(text: &str) -> Vec<String> {
    let mut lines = vec![String::new()];
    for word in text.split(' ').filter(|w| !w.is_empty()) {
        let line = lines.last_mut().expect("never empty");
        if line.is_empty() {
            line.push_str(word);
        } else if line.len() + 1 + word.len() <= WIDE {
            line.push(' ');
            line.push_str(word);
        } else {
            lines.push(word.into());
        }
    }
    lines
}

#[cfg(test)]
#[path = "letter_notice_text_tests.rs"]
mod tests;
