//! A letter that is deleted, moved or lost while a client is in the middle of reading it
//! (docs/mail-vm.md): what comes is right, up to where the connection ends.

use super::downloads::{packed, store};
use super::harness::*;
use super::memory::room;
use crate::mailbox::{Run, first_boot::RECOVERY_ADMIN, manifest};
use jkbase_common::mailbox::IMAP_PORT;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// What happens to a letter of which a client has read the beginning.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Meanwhile {
    /// Another connection deletes it, and the client reads on at once.
    Deleted,
    /// The client reads on only when the server has nothing left of the letter but its text.
    DeletedForGood,
    /// It gets flags, is copied and moved, and the folder it was in is deleted. The client waits
    /// as long as for `DeletedForGood`.
    Moved,
    /// Its text is lost, and nobody has deleted it.
    TextLost,
}

/// How the answer to `z FETCH 1 BODY.PEEK[]` ended.
#[derive(Debug, PartialEq)]
enum End {
    /// All of the letter, and the server says that this was all.
    Whole,
    /// The connection was closed after so many bytes of the letter, all of them right. The server
    /// didn't say that this was all.
    Cut(usize),
}

/// An error for any wrong byte, and for an answer that is completed without the whole letter.
fn end_of(got: &[u8], text: &str) -> Result<End, String> {
    let head = format!("* 1 FETCH (BODY[] {{{}}}\r\n", text.len());
    let item = [head.as_bytes(), text.as_bytes(), b")\r\n"].concat();
    let same = got.iter().zip(&item).take_while(|(a, b)| a == b).count();
    if same < got.len().min(item.len()) {
        let shown = &got[same..got.len().min(same + 100)];
        let shown = String::from_utf8_lossy(shown);
        return Err(format!("wrong from byte {same} on: {shown:?}"));
    }
    let Some(rest) = got.get(item.len()..) else {
        return Ok(End::Cut(same.saturating_sub(head.len()).min(text.len())));
    };
    let rest = String::from_utf8_lossy(rest);
    let mut lines = rest.split_inclusive("\r\n").peekable();
    while let Some(line) = lines.next() {
        if line.starts_with("z OK") && line.ends_with("completed\r\n") && lines.peek().is_none() {
            return Ok(End::Whole);
        }
        if !line.starts_with("* ") {
            return Err(format!("after the letter: {line:?}"));
        }
    }
    Ok(End::Cut(text.len()))
}

/// `end_of` tells a right answer from every kind of wrong one, so that the test below can fail.
#[test]
fn wrong_and_falsely_completed_answers_are_told_from_right_ones() {
    let text = packed(1, 3_000, "");
    let head = format!("* 1 FETCH (BODY[] {{{}}}\r\n", text.len());
    let done = "z OK FETCH completed\r\n";
    let whole = format!("{head}{text})\r\n{done}");
    let end = |got: &str| end_of(got.as_bytes(), &text);

    assert_eq!(end(&whole), Ok(End::Whole));
    let news = format!("{head}{text})\r\n* 0 EXISTS\r\n{done}");
    assert_eq!(end(&news), Ok(End::Whole));
    // Wherever the connection ends, it is no whole answer.
    for at in 0..whole.len() {
        let sent = at.saturating_sub(head.len()).min(text.len());
        let cut = end(&whole[..at]);
        // Only the last line may be cut within.
        let is_last = at > head.len() + text.len() + 3;
        assert!(cut == Ok(End::Cut(sent)) || is_last && cut.is_err(), "{at}");
    }

    let half = text.len() / 2;
    let (first, last) = text.split_at(half);
    for (what, wrong) in [
        ("completed early", format!("{head}{first})\r\n{done}")),
        ("completed at once", format!("{head}{first}{done}")),
        ("completed without it", done.to_string()),
        ("refused", "z NO gone\r\n".to_string()),
        (
            "a word instead of the rest",
            format!("{head}{first}* BYE\r\n"),
        ),
        (
            "shorter, and says so",
            format!("* 1 FETCH (BODY[] {{{half}}}\r\n{first})\r\n{done}"),
        ),
        ("a gap", format!("{head}{first}{})\r\n{done}", &last[1..])),
        ("twice", format!("{head}{first}{first}{last})\r\n{done}")),
        (
            "another letter",
            format!("{head}{first}{}", packed(2, 3_000, "")),
        ),
        ("too much", format!("{head}{text}x)\r\n{done}")),
        ("not completed", format!("{head}{text})\r\nz NO gone\r\n")),
        ("zeros", format!("{head}{first}{}", "\0".repeat(last.len()))),
    ] {
        assert!(end(&wrong).is_err(), "{what}: {:?}", end(&wrong));
    }
    for at in 0..head.len() + text.len() + 3 {
        let mut wrong = whole.clone().into_bytes();
        wrong[at] ^= 1;
        assert!(end_of(&wrong, &text).is_err(), "byte {at}");
    }
}

/// The largest file with a letter in it.
fn largest(dir: &Path) -> Option<(u64, PathBuf)> {
    let entries = std::fs::read_dir(dir).ok()?.flatten();
    entries
        .filter_map(|e| match e.metadata().ok()? {
            m if m.is_dir() => largest(&e.path()),
            m => Some((m.len(), e.path())),
        })
        .max()
}

/// Only for this test's server, to look into its queue, which the host's account may not.
const ADMIN_PASSWORD: &str = "going-0123456789-0123456789";

/// The server as it always runs, but with an administrator.
async fn serve_with_administrator(mail: &mut Mail) {
    let mut m = manifest(&Run::Serve, &mail.facts, &mail.paths);
    let admin = format!("{RECOVERY_ADMIN}:{{PLAIN}}{ADMIN_PASSWORD}");
    m.env.insert("STALWART_RECOVERY_ADMIN".into(), admin);
    mail.start(m, IMAP_PORT).await;
}

/// Waits until the server has taken away all it knew of the letters deleted so far. It does so
/// after its answer to `EXPUNGE`, and takes each off this list in the same write.
async fn deleted_for_good() {
    let begun = Instant::now();
    loop {
        let method = "x:IndexQueueStatus/get";
        let login = Some((RECOVERY_ADMIN, ADMIN_PASSWORD));
        let (_, all) = jmap(HOST, login, method, json!({"ids": null})).await;
        let list = all["methodResponses"][0][1]["list"].as_array();
        let list = list.unwrap_or_else(|| panic!("{all}"));
        let left = list
            .iter()
            .map(|queue| queue["queuedDeletions"].as_u64().expect("a number"))
            .sum::<u64>();
        if left == 0 {
            return;
        }
        assert!(begun.elapsed() < Duration::from_secs(120), "{all}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn all_ok(c: &mut Line, commands: &[&str]) {
    for command in commands {
        let said = c.imap(command).await;
        assert!(said.contains("a1 OK"), "{command}: {said}");
    }
}

/// A letter that another connection deletes while a client reads it comes whole if the client
/// reads on at once. If the server has to go on with it after what it knew of the letter is gone,
/// or if the letter's text is lost, the connection ends in the middle, and all that was sent is
/// right. Flags, copies and moves to other folders don't end it.
pub async fn a_letter_that_goes_is_never_sent_wrong(mail: &mut Mail) {
    mail.stop().await;
    serve_with_administrator(mail).await;
    let user = mail.make_mailbox("erin", "customer.example").await;
    room(mail, &user).await;
    let nudge = mail.make_mailbox("nudge", "customer.example").await;
    let mut other = Line::imap_as(&user).await;
    all_ok(&mut other, &["CREATE first", "CREATE second"]).await;
    let text = packed(1, 24_000_000, "");
    // The last one takes away the file that all of them have in common.
    for meanwhile in [
        Meanwhile::Deleted,
        Meanwhile::DeletedForGood,
        Meanwhile::Moved,
        Meanwhile::TextLost,
    ] {
        all_ok(&mut other, &["CREATE going"]).await;
        store(&user, "going", &text).await;
        store(&user, "going", "Subject: x\r\n\r\nx\r\n").await;
        let mut c = Line::imap_as(&user).await;
        all_ok(&mut c, &["SELECT going"]).await;
        c.send_bytes(b"z FETCH 1 BODY.PEEK[]\r\n").await;
        let mut got = c.read_some().await;
        // Somebody else's turn ends this one's.
        store(&nudge, "INBOX", "Subject: x\r\n\r\nx\r\n").await;
        all_ok(&mut other, &["SELECT going"]).await;
        match meanwhile {
            Meanwhile::Deleted | Meanwhile::DeletedForGood => {
                all_ok(&mut other, &["STORE 1 +FLAGS (\\Deleted)"]).await;
                assert!(other.imap("EXPUNGE").await.contains("1 EXPUNGE"));
                all_ok(&mut other, &["DELETE going"]).await;
            }
            Meanwhile::Moved => {
                // As programs without MOVE do it, and then with it. The small letter is deleted
                // last, so once that is done the server has been through all of this.
                let moves = [
                    "STORE 1 +FLAGS (\\Seen \\Flagged $Label1)",
                    "COPY 1 first",
                    "STORE 1 +FLAGS (\\Deleted)",
                    "EXPUNGE",
                    "SELECT first",
                    "MOVE 1 second",
                    "SELECT second",
                    "STORE 1 -FLAGS (\\Flagged)",
                    "SELECT going",
                    "STORE 1 +FLAGS (\\Deleted)",
                    "EXPUNGE",
                    "DELETE going",
                ];
                all_ok(&mut other, &moves).await;
            }
            Meanwhile::TextLost => {
                let (size, file) = largest(mail.data()).unwrap();
                assert!(size > 15_000_000, "{file:?}");
                std::fs::remove_file(file).unwrap();
            }
        }
        if matches!(meanwhile, Meanwhile::DeletedForGood | Meanwhile::Moved) {
            deleted_for_good().await;
        }
        loop {
            let more = c.read_some().await;
            got.extend(&more);
            if more.is_empty() || got.ends_with(b"completed\r\n") {
                break;
            }
        }
        let end = end_of(&got, &text).unwrap_or_else(|wrong| panic!("{meanwhile:?}: {wrong}"));
        println!("{meanwhile:?}: {end:?} of {}", text.len());
        match meanwhile {
            // On a slow machine what the server knew of it may be gone by then.
            Meanwhile::Deleted => (),
            Meanwhile::Moved => assert_eq!(end, End::Whole, "it was only moved"),
            Meanwhile::DeletedForGood | Meanwhile::TextLost => {
                let is_within = matches!(end, End::Cut(sent) if sent < text.len());
                assert!(
                    is_within,
                    "{meanwhile:?}: {end:?}, so it was all sent before"
                );
            }
        }
    }
    mail.stop().await;
    mail.serve().await;
}
