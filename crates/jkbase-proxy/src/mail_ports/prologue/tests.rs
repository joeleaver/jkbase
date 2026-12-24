use super::*;

/// Everything the client sends at once, then its end; what it was told, and the outcome.
async fn talk(input: &[u8]) -> (String, Result<(), &'static str>) {
    let (mut client, mut host) = tokio::io::duplex(64 * 1024);
    client.write_all(input).await.unwrap();
    client.shutdown().await.unwrap();
    let outcome = until_starttls(&mut host, "mail.example.test").await;
    drop(host);
    let mut told = String::new();
    client.read_to_string(&mut told).await.unwrap();
    (told, outcome)
}

fn codes(told: &str) -> Vec<&str> {
    told.lines().map(|l| &l[..3]).collect()
}

#[tokio::test]
async fn a_mail_program_gets_to_tls() {
    let (told, outcome) = talk(b"EHLO [10.0.0.5]\r\nstarttls\r\n").await;
    assert_eq!(outcome, Ok(()));
    assert_eq!(
        told,
        "220 mail.example.test ESMTP\r\n250-mail.example.test\r\n250-ENHANCEDSTATUSCODES\r\n\
         250 STARTTLS\r\n220 2.0.0 Ready to start TLS\r\n"
    );
}

#[tokio::test]
async fn nothing_but_the_four_commands_works_in_the_clear() {
    for line in [
        "AUTH PLAIN AGpvZQBzZWNyZXQ=",
        "MAIL FROM:<a@example.test>",
        "HELO x",
        "VRFY joe",
        "RSET",
        "DATA",
        "STARTTLSX",
        " EHLO x",
        "",
        "\0",
        "* OK",
    ] {
        let (told, _) = talk(format!("{line}\r\n").as_bytes()).await;
        assert_eq!(codes(&told), ["220", "530"], "{line:?}");
    }
    let (told, outcome) = talk(b"noop\r\nQUIT\r\nSTARTTLS\r\n").await;
    assert_eq!(codes(&told), ["220", "250", "221"]);
    assert!(outcome.is_err());
}

#[tokio::test]
async fn arguments_where_none_belong_dont_start_tls() {
    for line in ["STARTTLS now", "EHLO", "EHLO  "] {
        let (told, outcome) = talk(format!("{line}\r\n").as_bytes()).await;
        assert_eq!(codes(&told), ["220", "501"], "{line:?}");
        assert!(outcome.is_err());
    }
}

/// The injection: what stands behind STARTTLS in the clear must never reach the session, and TLS
/// isn't offered on top of it.
#[tokio::test]
async fn anything_behind_starttls_ends_the_connection() {
    for behind in ["MAIL FROM:<evil@example.test>\r\n", "\r\n", "E", "\0"] {
        let (told, outcome) = talk(format!("EHLO x\r\nSTARTTLS\r\n{behind}").as_bytes()).await;
        assert_eq!(outcome, Err("bytes behind STARTTLS"), "{behind:?}");
        assert!(!told.contains("Ready"), "{behind:?}: {told}");
    }
}

#[tokio::test]
async fn only_crlf_ends_a_line() {
    for bad in [
        "STARTTLS\n",
        "STARTTLS\r\r\n",
        "STARTTLS\rX\n",
        "NOOP\nSTARTTLS\r\n",
        "\n",
    ] {
        let (told, outcome) = talk(bad.as_bytes()).await;
        assert_eq!(outcome, Err("malformed line before STARTTLS"), "{bad:?}");
        assert_eq!(codes(&told), ["220", "500"], "{bad:?}");
    }
}

#[tokio::test]
async fn a_line_has_an_end_to_its_length() {
    let fits = format!("EHLO {}\r\n", "x".repeat(MAX_LINE - 7));
    assert_eq!(fits.len(), MAX_LINE);
    assert_eq!(codes(&talk(fits.as_bytes()).await.0)[1], "250");
    for long in [
        format!("EHLO {}\r\n", "x".repeat(MAX_LINE - 6)),
        "x".repeat(MAX_LINE),
        "x".repeat(60_000),
    ] {
        let (told, outcome) = talk(long.as_bytes()).await;
        assert_eq!(
            outcome,
            Err("malformed line before STARTTLS"),
            "{}",
            long.len()
        );
        assert_eq!(codes(&told), ["220", "500"], "{}", long.len());
    }
}

#[tokio::test]
async fn commands_run_out() {
    let (told, outcome) = talk("NOOP\r\n".repeat(MAX_COMMANDS + 5).as_bytes()).await;
    assert!(outcome.is_err());
    assert_eq!(codes(&told).len(), 1 + MAX_COMMANDS + 1);
    assert!(told.ends_with("421 4.7.0 Too many commands\r\n"));
}

/// Fuzz: whatever arrives, however it is cut up, TLS starts only if the lines up to the first
/// well-formed STARTTLS are well-formed and nothing stands behind it, and no input hangs it or
/// makes it say more than one answer per command.
#[tokio::test]
async fn any_input_in_any_pieces_starts_tls_only_on_a_clean_starttls() {
    const PIECES: [&[u8]; 14] = [
        b"EHLO x",
        b"STARTTLS",
        b"starttls ",
        b"NOOP",
        b"QUIT",
        b"AUTH",
        b"\r\n",
        b"\r\n",
        b"\r\n",
        b"\r",
        b"\n",
        b"\0",
        b" ",
        b"\xff\xfe",
    ];
    // xorshift: the same run every time.
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    let mut random = move |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as usize
    };
    let mut started = 0;
    for round in 0..20_000 {
        let mut input = Vec::new();
        for _ in 0..1 + random(9) {
            input.extend_from_slice(PIECES[random(PIECES.len())]);
        }
        let (mut client, mut host) = tokio::io::duplex(64 * 1024);
        // The host reads at most `step` bytes at a time.
        let step = 1 + random(12);
        let feed = async {
            for part in input.chunks(step) {
                let _ = client.write_all(part).await;
                tokio::task::yield_now().await;
            }
            let _ = client.shutdown().await;
            let mut told = Vec::new();
            let _ = client.read_to_end(&mut told).await;
            told
        };
        let speak = async {
            let r = until_starttls(&mut host, "h").await;
            // What a TLS handshake would still find.
            let mut rest = Vec::new();
            let _ = host.read_to_end(&mut rest).await;
            drop(host);
            (r, rest)
        };
        let (told, (outcome, rest)) = tokio::join!(feed, speak);
        let consumed = &input[..input.len() - rest.len()];
        if outcome.is_ok() {
            started += 1;
            let mut last: &[u8] = b"";
            for l in consumed.split_inclusive(|b| *b == b'\n') {
                assert!(l.ends_with(b"\r\n"), "{round}: {input:?}");
                let body = &l[..l.len() - 2];
                assert!(!body.contains(&b'\r'), "{round}: {input:?}");
                last = body;
            }
            let word = last.to_ascii_uppercase();
            assert_eq!(word.trim_ascii_end(), b"STARTTLS", "{round}: {input:?}");
        }
        let ready = b"Ready to start TLS";
        let offered = told.windows(ready.len()).any(|w| w == ready);
        assert_eq!(offered, outcome.is_ok(), "{round}: {input:?}");
    }
    assert!(started > 100, "the fuzz reached TLS only {started} times");
}

async fn greet(said: &[u8]) -> Result<(), &'static str> {
    let (mut vm, mut host) = tokio::io::duplex(64 * 1024);
    vm.write_all(said).await.unwrap();
    drop(vm);
    drop_greeting(&mut host).await
}

#[tokio::test]
async fn the_vms_greeting_is_one_220_and_nothing_more() {
    for ok in ["220 mail ready\r\n", "220-one\r\n220 two\r\n", "220\r\n"] {
        assert_eq!(greet(ok.as_bytes()).await, Ok(()), "{ok:?}");
    }
    for bad in [
        "421 busy\r\n",
        "220-one\r\n421 two\r\n",
        // An answer to something the client hasn't asked yet.
        "220 ready\r\n250 OK\r\n",
        "220 ready\r\n2",
        "220x\r\n",
        "\r\n",
        "22\r\n",
        "220 never ends",
        "",
    ] {
        assert!(greet(bad.as_bytes()).await.is_err(), "{bad:?}");
    }
    // Whole lines without an end count too.
    let endless = "220-x\r\n".repeat(5000);
    assert_eq!(
        greet(endless.as_bytes()).await,
        Err("the mail VM's greeting is too long")
    );
    assert!(greet(&[b'2'; 10_000]).await.is_err());
}
