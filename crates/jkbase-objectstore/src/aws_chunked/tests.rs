use super::recorded::*;
use super::*;

fn unsigned(checksum: Algorithm) -> Decoder {
    Decoder::new(Some(9), Some(checksum), Signatures::None)
}

/// Decode `pieces` as one stream: the data, and how many bytes the stream had.
fn decode(mut decoder: Decoder, pieces: &[&[u8]]) -> Result<(Vec<u8>, usize)> {
    let (mut data, mut end) = (Vec::new(), 0);
    for piece in pieces {
        let mut rest = *piece;
        while !rest.is_empty() && !decoder.is_done() {
            let (taken, decoded) = decoder.step(rest)?;
            data.extend_from_slice(decoded);
            end += taken;
            rest = &rest[taken..];
        }
    }
    decoder.finish()?;
    Ok((data, end))
}

type Case = (&'static str, fn() -> Decoder);
const RECORDED: [Case; 5] = [
    (CLI, || unsigned(Algorithm::Crc64Nvme)),
    (BOTO3_SHA256, || unsigned(Algorithm::Sha256)),
    (JS_STREAM, || unsigned(Algorithm::Crc32)),
    (JAVA.body, || {
        let signatures = Signatures::Verify(Box::new(JAVA.signer()));
        Decoder::new(Some(9), None, signatures)
    }),
    (JAVA_TRAILER.body, || {
        let signatures = Signatures::Verify(Box::new(JAVA_TRAILER.signer()));
        Decoder::new(Some(9), Some(Algorithm::Crc32), signatures)
    }),
];

#[test]
fn recorded_uploads_decode_however_they_are_split() {
    for (body, decoder) in RECORDED {
        let whole = Ok((DATA.as_bytes().to_vec(), body.len()));
        let body = body.as_bytes();
        for cut in 0..=body.len() {
            let (a, b) = body.split_at(cut);
            assert_eq!(decode(decoder(), &[a, b]), whole, "cut at {cut}");
            if cut < body.len() {
                assert_eq!(decode(decoder(), &[a]), Err(ChunkedError::Truncated));
            }
        }
        let bytes: Vec<&[u8]> = body.chunks(1).collect();
        assert_eq!(decode(decoder(), &bytes), whole);
        // The end is found with more behind it, as in a file joined from several streams.
        assert_eq!(decode(decoder(), &[body, body]), whole);
    }
    // minio-go's line end after the checksum, in both forms that have one.
    for (body, decoder) in [RECORDED[2], RECORDED[4]] {
        let (start, checksum) = body.split_at(body.find("x-amz-checksum").unwrap());
        let body = format!("{start}{}", checksum.replacen("\r\n", "\n\r\n", 1));
        let bytes: Vec<&[u8]> = body.as_bytes().chunks(1).collect();
        assert_eq!(decode(decoder(), &bytes).unwrap().0, DATA.as_bytes());
        assert!(closing(body.as_bytes()).is_some());
    }
    // A stored file: no declared length, no request to check signatures against.
    let stored = Decoder::new(None, Some(Algorithm::Crc32), Signatures::Unchecked);
    let body = JAVA_TRAILER.body.as_bytes();
    assert_eq!(decode(stored, &[body]).unwrap().0, DATA.as_bytes());
}

#[test]
fn malformed_streams_are_refused() {
    let crc = "x-amz-checksum-crc32:y/Q5Jg==\r\n";
    let long = "0".repeat(1000);
    let malformed = |body: String| {
        let refused = decode(unsigned(Algorithm::Crc32), &[body.as_bytes()]);
        assert!(
            matches!(refused, Err(ChunkedError::Malformed(_))),
            "{body:?}: {refused:?}"
        );
    };
    for body in [
        "a plain file\r\n".to_string(),
        format!("\r\n9\r\n123456789\r\n0\r\n{crc}\r\n"),
        format!("+9\r\n123456789\r\n0\r\n{crc}\r\n"),
        format!("0x9\r\n123456789\r\n0\r\n{crc}\r\n"),
        format!("9 \r\n123456789\r\n0\r\n{crc}\r\n"),
        format!("9\n123456789\r\n0\r\n{crc}\r\n"),
        // Longer lines than any real one, ended or not.
        format!("{long}9\r\n123456789\r\n0\r\n{crc}\r\n"),
        format!("9;{long}"),
        format!("9\r\n123456789\r\n0\r\nx-amz-checksum-crc32:{long}"),
        // An extension and a signature the unsigned form doesn't have.
        format!("9;a=b\r\n123456789\r\n0\r\n{crc}\r\n"),
        JAVA_TRAILER.body.to_string(),
        // More than declared, in one chunk or several, up to an overflow.
        format!("a\r\n1234567890\r\n0\r\n{crc}\r\n"),
        "9\r\n123456789\r\n1\r\n0\r\n".to_string(),
        "1\r\n1\r\nffffffffffffffff\r\n".to_string(),
        // A size its data doesn't keep to.
        format!("8\r\n123456789\r\n0\r\n{crc}\r\n"),
        // Trailers: none, another one, twice, not a checksum.
        "9\r\n123456789\r\n0\r\n\r\n".to_string(),
        "9\r\n123456789\r\n0\r\nx-amz-checksum-crc32c:4waSgw==\r\n\r\n".to_string(),
        format!("9\r\n123456789\r\n0\r\n{crc}{crc}\r\n"),
        "9\r\n123456789\r\n0\r\nx-amz-checksum-crc32:y/Q5Jg==\n\n\r\n\r\n".to_string(),
        "9\r\n123456789\r\n0\r\nx-amz-checksum-crc32:?\r\n\r\n".to_string(),
    ] {
        malformed(body);
    }

    let short = format!("8\r\n12345678\r\n0\r\n{crc}\r\n");
    assert_eq!(
        decode(unsigned(Algorithm::Crc32), &[short.as_bytes()]),
        Err(ChunkedError::WrongLength {
            declared: 9,
            actual: 8
        })
    );
    let changed = format!("9\r\n123456780\r\n0\r\n{crc}\r\n");
    assert_eq!(
        decode(unsigned(Algorithm::Crc32), &[changed.as_bytes()]),
        Err(ChunkedError::ChecksumMismatch("x-amz-checksum-crc32"))
    );
    // One byte a chunk: allowed for a small body, not for a large one.
    let tiny = "1\r\nx\r\n".repeat(20_000);
    let decoder = Decoder::new(Some(20_000), Some(Algorithm::Crc32), Signatures::None);
    assert_eq!(
        decode(decoder, &[tiny.as_bytes()]),
        Err(ChunkedError::Malformed("too many small chunks"))
    );
}

#[test]
fn changed_signed_streams_are_refused() {
    for (body, decoder) in [RECORDED[3], RECORDED[4]] {
        // Data, the first chunk's signature, the last chunk's.
        let last = body.rfind("0;chunk-signature=").unwrap();
        for at in [84, 20, last + 20] {
            let mut changed = body.as_bytes().to_vec();
            changed[at] = if changed[at] == b'0' { b'1' } else { b'0' };
            assert_eq!(
                decode(decoder(), &[&changed]),
                Err(ChunkedError::SignatureMismatch),
                "changed at {at}"
            );
        }
    }
    let mut changed = JAVA_TRAILER.body.as_bytes().to_vec();
    let at = changed.len() - 5;
    changed[at] = if changed[at] == b'0' { b'1' } else { b'0' };
    assert_eq!(
        decode(RECORDED[4].1(), &[&changed]),
        Err(ChunkedError::SignatureMismatch)
    );
}

#[test]
fn a_files_ends_tell_its_form() {
    for ((body, _), (size, signed, checksum)) in RECORDED.iter().zip([
        (9, false, Some(Algorithm::Crc64Nvme)),
        (9, false, Some(Algorithm::Sha256)),
        (4, false, Some(Algorithm::Crc32)),
        (9, true, None),
        (9, true, Some(Algorithm::Crc32)),
    ]) {
        let body = body.as_bytes();
        assert_eq!(opening(body), Some(Opening { size, signed }));
        let end = closing(body).unwrap();
        assert_eq!((end.signed, end.checksum), (signed, checksum));
        assert_eq!(body[end.at], b'0');
        assert_eq!(closing(&body[end.at..]), Some(Closing { at: 0, ..end }));
        // Cut short, or followed by anything, it is no end.
        assert_eq!(closing(&body[..body.len() - 1]), None);
        assert_eq!(closing(&[body, b"x"].concat()), None);
    }
    for plain in ["", "123456789", "hello\r\n", "9;a=b\r\n", "\r\n"] {
        assert_eq!(opening(plain.as_bytes()), None, "{plain:?}");
        assert_eq!(closing(plain.as_bytes()), None, "{plain:?}");
    }
}
