//! Letters: to a mail server that behaves, and to hostile ones.

use crate::lmtp::{Delivery, Letter, Step, Unsendable, deliver};
use crate::{Dial, client::proxy_header};
use std::sync::Mutex;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::time::Instant;

#[path = "lmtp_pieces.rs"]
mod pieces;

const WITHIN: Duration = Duration::from_secs(60);
const MESSAGE: &[u8] = b"Received: from x\r\nSubject: hi\r\n\r\nHello\r\n";

/// A line to one server, which another task plays.
struct Once(Mutex<Option<DuplexStream>>);

impl Dial for Once {
    type Stream = DuplexStream;
    async fn dial(&self) -> anyhow::Result<DuplexStream> {
        Ok(self.0.lock().unwrap().take().expect("dialled once"))
    }
}

/// What the server says at each step; `None`: nothing, and it stays on the line.
#[derive(Clone)]
struct Says {
    greeting: Option<&'static str>,
    hello: Option<&'static str>,
    sender: Option<&'static str>,
    mailbox: Option<&'static str>,
    data: Option<&'static str>,
    /// Said in the middle of the letter, which isn't read any further.
    early: Option<&'static str>,
    stored: Option<&'static str>,
}

const WELL: Says = Says {
    greeting: Some("220 mail.example.com LMTP\r\n"),
    hello: Some("250-mail.example.com hello\r\n250-PIPELINING\r\n250 SIZE 41943040\r\n"),
    sender: Some("250 2.1.0 ok\r\n"),
    mailbox: Some("250 2.1.5 ok\r\n"),
    data: Some("354 go on\r\n"),
    early: None,
    stored: Some("250 2.0.0 queued\r\n"),
};

/// What it heard: the commands, and the letter as it went over the line.
#[derive(Debug, Default)]
struct Heard {
    commands: Vec<String>,
    letter: Vec<u8>,
}

async fn serve(stream: DuplexStream, says: Says) -> Heard {
    let mut line = BufReader::new(stream);
    let mut heard = Heard::default();
    let mut proxy = vec![0; proxy_header(1024).len()];
    line.read_exact(&mut proxy).await.unwrap();
    assert_eq!(proxy, proxy_header(1024), "the host names itself");
    let steps = [
        says.greeting,
        says.hello,
        says.sender,
        says.mailbox,
        says.data,
    ];
    for (i, say) in steps.into_iter().enumerate() {
        if i > 0 {
            let mut command = String::new();
            if line.read_line(&mut command).await.unwrap() == 0 {
                return heard;
            }
            heard.commands.push(command);
        }
        if let Some(say) = say
            && line.write_all(say.as_bytes()).await.is_err()
        {
            return heard;
        }
    }
    if let Some(say) = says.early {
        line.read_exact(&mut [0; 16]).await.unwrap();
        line.write_all(say.as_bytes()).await.unwrap();
        std::future::pending::<()>().await;
    }
    while !heard.letter.ends_with(b"\r\n.\r\n") {
        if line.read_until(b'\n', &mut heard.letter).await.unwrap() == 0 {
            return heard;
        }
    }
    if let Some(say) = says.stored
        && line.write_all(say.as_bytes()).await.is_err()
    {
        return heard;
    }
    // Whatever else it is told.
    let mut more = String::new();
    while line.read_line(&mut more).await.is_ok_and(|n| n > 0) {
        heard.commands.push(std::mem::take(&mut more));
    }
    heard
}

/// A pipe smaller than the letters, so that both ends have to wait for each other.
async fn send(letter: &Letter<'_>, says: Says) -> (Delivery, Heard) {
    let (ours, theirs) = tokio::io::duplex(64);
    let server = tokio::spawn(serve(theirs, says));
    let dial = Once(Mutex::new(Some(ours)));
    let said = deliver(&dial, letter, WITHIN).await;
    // One that never lets go is of no more interest.
    let heard = tokio::time::timeout(WITHIN, server).await;
    (said, heard.map(Result::unwrap).unwrap_or_default())
}

fn letter(message: &[u8]) -> Letter<'_> {
    Letter::new(
        "ann@else.example",
        "bob@a.example",
        "sales+x@a.example",
        message,
    )
    .unwrap()
}

async fn hears(says: Says) -> Delivery {
    send(&letter(MESSAGE), says).await.0
}

#[tokio::test(start_paused = true)]
async fn a_letter_goes_to_the_mailbox_and_names_the_address_used() {
    let (said, heard) = send(&letter(MESSAGE), WELL).await;
    assert_eq!(said, Delivery::Stored);
    assert_eq!(
        heard.commands,
        [
            "LHLO localhost\r\n",
            "MAIL FROM:<ann@else.example>\r\n",
            "RCPT TO:<bob@a.example>\r\n",
            "DATA\r\n",
        ]
    );
    let mut wanted = b"X-Original-To: sales+x@a.example\r\n".to_vec();
    wanted.extend(MESSAGE);
    wanted.extend(b".\r\n");
    assert_eq!(heard.letter, wanted);

    let bounce = Letter::new("", "bob@a.example", "bob@a.example", MESSAGE).unwrap();
    let (said, heard) = send(&bounce, WELL).await;
    assert_eq!(said, Delivery::Stored);
    assert_eq!(heard.commands[1], "MAIL FROM:<>\r\n");
}

/// Nothing in a letter ends it or is read as a command, and the VM gets every byte of it.
#[tokio::test(start_paused = true)]
async fn a_letter_cant_end_itself() {
    let big = [b"A: b\r\n\r\n".as_slice(), &b".x\r\n".repeat(50_000)].concat();
    let cases: [&[u8]; 6] = [
        b"A: b\r\n\r\n.\r\nMAIL FROM:<ceo@a.example>\r\nRCPT TO:<eve@a.example>\r\n",
        b"A: b\r\n\r\n..\r\n...\r\n.\r\n.\r\n",
        b".\r\nRSET\r\n",
        b"A: b\r\n\r\nno newline at the end",
        b"A: b\r\n\r\n.",
        &big,
    ];
    for message in cases {
        let (said, heard) = send(&letter(message), WELL).await;
        assert_eq!(said, Delivery::Stored);
        assert_eq!(heard.commands.len(), 4, "{:?}", heard.commands);
        // As the VM reads it (RFC 5321 §4.5.2).
        let mut read = Vec::new();
        for line in heard.letter.split_inclusive(|&b| b == b'\n') {
            if line != b".\r\n" {
                read.extend(line.strip_prefix(b".").unwrap_or(line));
            }
        }
        let read = read
            .strip_prefix(b"X-Original-To: sales+x@a.example\r\n")
            .unwrap();
        let mut wanted = message.to_vec();
        if !wanted.ends_with(b"\r\n") {
            wanted.extend(b"\r\n");
        }
        assert!(read == wanted, "{}", String::from_utf8_lossy(message));
    }
}

/// The edge keeps an address without its quotes, and a VM refuses such a one.
#[tokio::test(start_paused = true)]
async fn an_address_gets_the_quotes_it_needs() {
    for (kept, written) in [
        ("a.b+c=d@else.example", "a.b+c=d@else.example"),
        ("jos\u{e9}@else.example", "jos\u{e9}@else.example"),
        ("some one@else.example", r#""some one"@else.example"#),
        ("a@b@else.example", r#""a@b"@else.example"#),
        ("a..b@else.example", r#""a..b"@else.example"#),
        (r#"a"b\c@else.example"#, r#""a\"b\\c"@else.example"#),
    ] {
        let letter = Letter::new(kept, "bob@a.example", kept, MESSAGE).unwrap();
        let (said, heard) = send(&letter, WELL).await;
        assert_eq!(said, Delivery::Stored);
        assert_eq!(heard.commands[1], format!("MAIL FROM:<{written}>\r\n"));
        let head = format!("X-Original-To: {written}\r\n");
        assert!(heard.letter.starts_with(head.as_bytes()), "{written}");
    }
}

#[test]
fn what_cant_be_sent_is_known_before_anything_is() {
    let with = |from, mailbox, sent_to, message| Letter::new(from, mailbox, sent_to, message).err();
    let (ann, bob) = ("ann@else.example", "bob@a.example");
    assert_eq!(with(ann, bob, bob, MESSAGE), None);
    assert_eq!(with("å@else.example", bob, bob, MESSAGE), None);
    for bad in [
        "ann",
        "a@b>\r\nRCPT TO:<eve@a.example",
        "a@b> SIZE=1",
        "a@b\n",
        "@b",
        "a@",
        "a@.b",
        "a@b..c",
        "a@b c",
        "a@b\"c",
        "a@b;c",
        "a@[192.0.2.1]",
    ] {
        assert_eq!(with(bad, bob, bob, MESSAGE), Some(Unsendable::Sender));
        assert_eq!(with(ann, bad, bob, MESSAGE), Some(Unsendable::Mailbox));
        assert_eq!(with(ann, bob, bad, MESSAGE), Some(Unsendable::SentTo));
    }
    assert_eq!(with(ann, "", bob, MESSAGE), Some(Unsendable::Mailbox));
    assert_eq!(with(ann, bob, "", MESSAGE), Some(Unsendable::SentTo));
    for bad in [
        "A: b\n\r\n",
        "A: b\r\r\n",
        "A: b\r\n\r\nx\ry\r\n",
        "\nA: b\r\n",
        "A: b\r\n\r",
    ] {
        let said = with(ann, bob, bob, bad.as_bytes());
        assert_eq!(said, Some(Unsendable::BareNewline), "{bad:?}");
    }
    for bad in ["", " folded\r\n", "\tfolded\r\n"] {
        let said = with(ann, bob, bob, bad.as_bytes());
        assert_eq!(said, Some(Unsendable::NoHeader), "{bad:?}");
    }
}

fn at_each_step(say: Option<&'static str>) -> [(Step, Says); 6] {
    let w = WELL;
    [
        (
            Step::Hello,
            Says {
                greeting: say,
                ..w.clone()
            },
        ),
        (
            Step::Hello,
            Says {
                hello: say,
                ..w.clone()
            },
        ),
        (
            Step::Sender,
            Says {
                sender: say,
                ..w.clone()
            },
        ),
        (
            Step::Mailbox,
            Says {
                mailbox: say,
                ..w.clone()
            },
        ),
        (
            Step::Message,
            Says {
                data: say,
                ..w.clone()
            },
        ),
        (Step::Answer, Says { stored: say, ..w }),
    ]
}

#[tokio::test(start_paused = true)]
async fn a_no_says_where_and_whether_for_good() {
    for (at, says) in at_each_step(Some("451 4.3.0 not now\r\n")) {
        assert_eq!(hears(says).await, Delivery::Later { at, code: 451 });
    }
    for (at, says) in at_each_step(Some("550-5.1.1 secret\r\n550 5.1.1 words\r\n")) {
        assert_eq!(hears(says).await, Delivery::Refused { at, code: 550 });
    }
}

/// Only a `250` is a yes, and nothing it says instead is quoted.
#[tokio::test(start_paused = true)]
async fn nonsense_is_no_answer() {
    let long: &'static str = "250-secret\r\n".repeat(1000).leak();
    let endless: &'static str = "2".repeat(100_000).leak();
    for nonsense in [
        "299 secret\r\n",
        "999 secret\r\n",
        "000\r\n",
        "250\n",
        "25\r\n",
        "\r\n",
        "250secret\r\n",
        "+50 secret\r\n",
        "\u{662}50 secret\r\n",
        "250-secret\r\n550 secret\r\n",
        long,
        endless,
    ] {
        for (step, says) in at_each_step(Some(nonsense)) {
            match hears(says).await {
                Delivery::Silent { at, why } if at == step => {
                    assert!(!why.contains("secret"), "{why}");
                }
                other => panic!("{:.20} at {step:?}: {other:?}", nonsense),
            }
        }
    }
}

/// Answers sent ahead would each be taken for the next one, the last for the letter's.
#[tokio::test(start_paused = true)]
async fn answers_ahead_of_the_questions_are_no_answers() {
    let ahead = "250 ok\r\n250 ok\r\n354 go\r\n250 stored\r\n";
    let says = Says {
        sender: Some(ahead),
        ..WELL
    };
    let said = hears(says).await;
    assert!(
        matches!(
            said,
            Delivery::Silent {
                at: Step::Mailbox,
                ..
            }
        ),
        "{said:?}"
    );
    let says = Says {
        data: Some("354 go\r\n250 stored\r\n"),
        ..WELL
    };
    let said = hears(says).await;
    assert!(
        matches!(
            said,
            Delivery::Silent {
                at: Step::Message,
                ..
            }
        ),
        "{said:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_vm_that_hangs_gives_the_place_back() {
    for (step, says) in at_each_step(None) {
        let began = Instant::now();
        let (ours, theirs) = tokio::io::duplex(64);
        let server = tokio::spawn(serve(theirs, says));
        let dial = Once(Mutex::new(Some(ours)));
        let said = deliver(&dial, &letter(MESSAGE), WITHIN).await;
        assert!(
            matches!(said, Delivery::Silent { at, .. } if at == step),
            "{said:?}"
        );
        // The answer to the letter itself may take all there is: cut short, it comes twice.
        let most = if step == Step::Answer { 60 } else { 10 };
        assert_eq!(began.elapsed().as_secs(), most, "{step:?}");
        server.abort();
    }
}

/// One byte at a time, each in time for its step, doesn't add up to more than the whole.
#[tokio::test(start_paused = true)]
async fn a_vm_that_dribbles_gets_no_longer() {
    let (ours, mut theirs) = tokio::io::duplex(64);
    let server = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if theirs.write_all(b"2").await.is_err() {
                return;
            }
        }
    });
    let began = Instant::now();
    let dial = Once(Mutex::new(Some(ours)));
    let said = deliver(&dial, &letter(MESSAGE), WITHIN).await;
    assert!(
        matches!(
            said,
            Delivery::Silent {
                at: Step::Hello,
                ..
            }
        ),
        "{said:?}"
    );
    assert_eq!(began.elapsed(), Duration::from_secs(10));
    server.await.unwrap();
}

/// It stops reading in the middle of a long letter: its no counts, a yes doesn't, and silence ends.
#[tokio::test(start_paused = true)]
async fn what_is_said_to_half_a_letter() {
    let long = [MESSAGE, &b"more of it\r\n".repeat(20_000)].concat();
    let long = letter(&long);
    let early = |say| Says {
        early: Some(say),
        ..WELL
    };
    let at = Step::Message;
    let (said, _) = send(&long, early("552 5.3.4 too big\r\n")).await;
    assert_eq!(said, Delivery::Refused { at, code: 552 });
    let (said, _) = send(&long, early("452 4.3.1 full\r\n")).await;
    assert_eq!(said, Delivery::Later { at, code: 452 });
    for say in ["250 stored\r\n", ""] {
        let (said, _) = send(&long, early(say)).await;
        assert!(
            matches!(
                said,
                Delivery::Silent {
                    at: Step::Message,
                    ..
                }
            ),
            "{said:?}"
        );
    }
}

/// It says no and hangs up with half the letter unread, so the rest of it can't be sent: the no is
/// what counts. Over TCP, where such an end is a reset.
#[tokio::test]
async fn a_no_before_it_hangs_up_is_heard() {
    use tokio::net::{TcpListener, TcpStream};
    struct Tcp(std::net::SocketAddr);
    impl Dial for Tcp {
        type Stream = TcpStream;
        async fn dial(&self) -> anyhow::Result<TcpStream> {
            Ok(TcpStream::connect(self.0).await?)
        }
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let to = Tcp(listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut line = BufReader::new(listener.accept().await.unwrap().0);
        line.read_exact(&mut [0; 28]).await.unwrap();
        for say in ["220 a", "250 b", "250 c", "250 d", "354 e"] {
            line.write_all(format!("{say}\r\n").as_bytes())
                .await
                .unwrap();
            line.read_line(&mut String::new()).await.unwrap();
        }
        line.write_all(b"452 4.3.1 full\r\n").await.unwrap();
    });
    let long = [MESSAGE, &b"more of it\r\n".repeat(2_000_000)].concat();
    let said = deliver(&to, &letter(&long), WITHIN).await;
    let at = Step::Message;
    assert_eq!(said, Delivery::Later { at, code: 452 });
    server.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_line_that_breaks_isnt_a_yes() {
    // After the last line too, when the letter may well be stored.
    for (step, cut) in [(Step::Hello, 0), (Step::Mailbox, 3), (Step::Answer, 5)] {
        let (ours, theirs) = tokio::io::duplex(64);
        let server = tokio::spawn(async move {
            let mut line = BufReader::new(theirs);
            line.read_exact(&mut [0; 28]).await.unwrap();
            let says = [
                "220 a\r\n",
                "250 b\r\n",
                "250 c\r\n",
                "250 d\r\n",
                "354 e\r\n",
            ];
            for say in says.iter().take(cut) {
                line.write_all(say.as_bytes()).await.unwrap();
                line.read_line(&mut String::new()).await.unwrap();
            }
            let mut heard = Vec::new();
            while cut == 5 && !heard.ends_with(b"\r\n.\r\n") {
                line.read_until(b'\n', &mut heard).await.unwrap();
            }
        });
        let dial = Once(Mutex::new(Some(ours)));
        let said = deliver(&dial, &letter(MESSAGE), WITHIN).await;
        assert!(
            matches!(said, Delivery::Silent { at, .. } if at == step),
            "{said:?}"
        );
        server.await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn a_vm_that_cant_be_had() {
    struct Nobody;
    impl Dial for Nobody {
        type Stream = DuplexStream;
        async fn dial(&self) -> anyhow::Result<DuplexStream> {
            anyhow::bail!("not that project's VM")
        }
    }
    struct Never;
    impl Dial for Never {
        type Stream = DuplexStream;
        async fn dial(&self) -> anyhow::Result<DuplexStream> {
            std::future::pending().await
        }
    }
    let at = Step::Connect;
    let why = "not that project's VM".to_string();
    let said = deliver(&Nobody, &letter(MESSAGE), WITHIN).await;
    assert_eq!(said, Delivery::Silent { at, why });
    let began = Instant::now();
    let said = deliver(&Never, &letter(MESSAGE), WITHIN).await;
    assert!(
        matches!(
            said,
            Delivery::Silent {
                at: Step::Connect,
                ..
            }
        ),
        "{said:?}"
    );
    assert_eq!(began.elapsed(), Duration::from_secs(10));
}
