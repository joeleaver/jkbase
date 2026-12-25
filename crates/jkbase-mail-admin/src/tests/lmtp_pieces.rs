//! A letter whose message comes in pieces: the same letter however it is cut, and none if it breaks off.

use super::*;
use crate::lmtp::{BrokenOff, Envelope, Pieces, deliver_pieces};
use hyper::body::Bytes;

struct Cut {
    pieces: std::vec::IntoIter<Bytes>,
    ends: Result<Option<Bytes>, BrokenOff>,
}

impl Pieces for Cut {
    async fn next(&mut self) -> Result<Option<Bytes>, BrokenOff> {
        self.pieces
            .next()
            .map_or(self.ends.clone(), |p| Ok(Some(p)))
    }
}

async fn send_cut(
    pieces: &[&[u8]],
    ends: Result<Option<Bytes>, BrokenOff>,
    says: Says,
) -> (Delivery, Heard) {
    let envelope = Envelope::new("ann@else.example", "bob@a.example", "sales+x@a.example");
    let pieces: Vec<_> = pieces.iter().map(|p| Bytes::copy_from_slice(p)).collect();
    let pieces = pieces.into_iter();
    let (ours, theirs) = tokio::io::duplex(64);
    let server = tokio::spawn(serve(theirs, says));
    let dial = Once(Mutex::new(Some(ours)));
    let mut cut = Cut { pieces, ends };
    let said = deliver_pieces(&dial, &envelope.unwrap(), &mut cut, WITHIN).await;
    (said, server.await.unwrap())
}

#[tokio::test(start_paused = true)]
async fn it_is_the_same_letter_however_it_is_cut() {
    let message = b".A: b\r\n\r\n.\r\n..x\r\n.\r\nMAIL FROM:<c@d.example>\r\n.";
    let (_, whole) = send(&letter(message), WELL).await;
    for at in 0..=message.len() {
        let (a, b) = message.split_at(at);
        let (said, heard) = send_cut(&[a, b"", b], Ok(None), WELL).await;
        assert_eq!(said, Delivery::Stored);
        assert_eq!(heard.letter, whole.letter, "cut at {at}");
        assert_eq!(heard.commands, whole.commands);
    }
    let each: Vec<&[u8]> = message.chunks(1).collect();
    let (_, heard) = send_cut(&each, Ok(None), WELL).await;
    assert_eq!(heard.letter, whole.letter);
}

/// The VM never hears the last line, so it has no letter, even if all bytes of the message went out.
#[tokio::test(start_paused = true)]
async fn one_that_breaks_off_or_turns_out_wrong_is_no_letter() {
    let none = |heard: &Heard| {
        assert!(!heard.letter.ends_with(b"\r\n.\r\n"));
        assert_eq!(heard.commands.len(), 4);
    };
    let (said, heard) = send_cut(&[MESSAGE], Err(BrokenOff), WELL).await;
    assert_eq!(said, Delivery::BrokenOff);
    none(&heard);
    let cases: [(&[&[u8]], Unsendable); 7] = [
        (&[b"A: b\r", b"x"], Unsendable::BareNewline),
        (&[b"A: b", b"\n"], Unsendable::BareNewline),
        (&[b"A: b\r\n", b"\n"], Unsendable::BareNewline),
        (&[b"A: b\r"], Unsendable::BareNewline),
        (&[b"", b" A: b\r\n"], Unsendable::NoHeader),
        (&[b"\tA: b\r\n"], Unsendable::NoHeader),
        (&[], Unsendable::NoHeader),
    ];
    for (pieces, why) in cases {
        let (said, heard) = send_cut(pieces, Ok(None), WELL).await;
        assert_eq!(said, Delivery::Unsendable(why), "{pieces:?}");
        none(&heard);
    }
}
