//! Signing and verifying, against each other and AWS's own figures.

use super::*;

/// Parse "/path?a=b&c=d" into (path, query pairs) the way the server would.
fn split(url: &str) -> (String, Vec<(String, String)>) {
    let (path, qs) = url.split_once('?').unwrap();
    let pairs = qs
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (pct_decode(k), pct_decode(v)))
        .collect();
    (path.to_string(), pairs)
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let h = u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap_or(b'%');
            out.push(h);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

const KEY: &str = "AKIAEXAMPLE";
const SECRET: &str = "supersecretkey";
const NOW: u64 = 1_700_000_000;

fn lookup(k: &str) -> Option<String> {
    (k == KEY).then(|| SECRET.to_string())
}

#[test]
fn presign_then_verify_round_trips() {
    let url = presign(
        "GET",
        "s3.jkbase.app",
        "/bucket/dir/obj.txt",
        KEY,
        SECRET,
        "us-east-1",
        900,
        NOW,
    );
    let (path, q) = split(&url);
    assert_eq!(
        verify_presigned("GET", "s3.jkbase.app", &path, &q, lookup, NOW + 100),
        Ok(KEY.to_string())
    );
}

#[test]
fn presign_with_special_char_key_round_trips() {
    // The minted URL must carry the ENCODED path (the form the signature covers); the
    // server pct-decodes the received path before verifying, so decode-then-verify
    // passes. (Before the fix the URL embedded the raw key, so a space/& key never
    // verified.)
    for key in ["/b/a b", "/b/a&b", "/b/p l/u s"] {
        let url = presign(
            "GET",
            "s3.jkbase.app",
            key,
            KEY,
            SECRET,
            "us-east-1",
            900,
            NOW,
        );
        let (enc_path, q) = split(&url);
        assert!(!enc_path.contains(' '), "path left unencoded: {enc_path}");
        let decoded = pct_decode(&enc_path); // what the server does before verify_presigned
        assert_eq!(
            verify_presigned("GET", "s3.jkbase.app", &decoded, &q, lookup, NOW + 10),
            Ok(KEY.to_string()),
            "key {key:?}"
        );
    }
}

#[test]
fn tampered_signature_is_rejected() {
    let url = presign(
        "GET",
        "s3.jkbase.app",
        "/b/k",
        KEY,
        SECRET,
        "us-east-1",
        900,
        NOW,
    );
    let (path, mut q) = split(&url);
    for (k, v) in q.iter_mut() {
        if k == "X-Amz-Signature" {
            v.replace_range(0..1, "0"); // flip the first sig char
        }
    }
    assert!(verify_presigned("GET", "s3.jkbase.app", &path, &q, lookup, NOW).is_err());
}

#[test]
fn presign_rejects_unbounded_expiry_and_future_date() {
    // Expiry beyond the 7-day cap is rejected even with a valid signature.
    let url = presign(
        "GET",
        "s3.jkbase.app",
        "/b/k",
        KEY,
        SECRET,
        "us-east-1",
        700_000,
        NOW,
    );
    let (path, q) = split(&url);
    assert!(verify_presigned("GET", "s3.jkbase.app", &path, &q, lookup, NOW).is_err());
    // A future-dated signature (signed_at well ahead of now) is rejected.
    let url2 = presign(
        "GET",
        "s3.jkbase.app",
        "/b/k",
        KEY,
        SECRET,
        "us-east-1",
        900,
        NOW + 100_000,
    );
    let (path2, q2) = split(&url2);
    assert!(verify_presigned("GET", "s3.jkbase.app", &path2, &q2, lookup, NOW).is_err());
    // A normal one still round-trips.
    let url3 = presign(
        "GET",
        "s3.jkbase.app",
        "/b/k",
        KEY,
        SECRET,
        "us-east-1",
        900,
        NOW,
    );
    let (path3, q3) = split(&url3);
    assert!(verify_presigned("GET", "s3.jkbase.app", &path3, &q3, lookup, NOW + 10).is_ok());
}

#[test]
fn expired_url_is_rejected() {
    let url = presign(
        "GET",
        "s3.jkbase.app",
        "/b/k",
        KEY,
        SECRET,
        "us-east-1",
        60,
        NOW,
    );
    let (path, q) = split(&url);
    assert!(verify_presigned("GET", "s3.jkbase.app", &path, &q, lookup, NOW + 61).is_err());
}

#[test]
fn wrong_secret_and_unknown_key_are_rejected() {
    let url = presign(
        "GET",
        "s3.jkbase.app",
        "/b/k",
        KEY,
        "OTHER-SECRET",
        "us-east-1",
        900,
        NOW,
    );
    let (path, q) = split(&url);
    // Signed with a different secret than `lookup` returns -> mismatch.
    assert!(verify_presigned("GET", "s3.jkbase.app", &path, &q, lookup, NOW).is_err());
    // Unknown key -> rejected before signature check.
    assert!(verify_presigned("GET", "s3.jkbase.app", &path, &q, |_| None, NOW).is_err());
}

#[test]
fn host_and_method_are_bound() {
    let url = presign(
        "GET",
        "s3.jkbase.app",
        "/b/k",
        KEY,
        SECRET,
        "us-east-1",
        900,
        NOW,
    );
    let (path, q) = split(&url);
    // Different host or method must not validate (they're in the signature).
    assert!(verify_presigned("GET", "evil.example.com", &path, &q, lookup, NOW).is_err());
    assert!(verify_presigned("PUT", "s3.jkbase.app", &path, &q, lookup, NOW).is_err());
}

fn hdrs(amzd: &str, payload: &str) -> std::collections::HashMap<String, String> {
    [
        ("x-amz-date".to_string(), amzd.to_string()),
        ("x-amz-content-sha256".to_string(), payload.to_string()),
    ]
    .into_iter()
    .collect()
}

#[test]
fn header_sign_then_verify_round_trips() {
    let q: Vec<(String, String)> = vec![];
    let (auth, amzd) = sign_header(
        "PUT",
        "s3.jkbase.app",
        "/bucket/key",
        &q,
        "UNSIGNED-PAYLOAD",
        KEY,
        SECRET,
        "us-east-1",
        NOW,
    );
    let h = hdrs(&amzd, "UNSIGNED-PAYLOAD");
    assert_eq!(
        verify_header(
            "PUT",
            "s3.jkbase.app",
            "/bucket/key",
            &q,
            &h,
            &auth,
            lookup,
            NOW + 10
        ),
        Ok(KEY.to_string())
    );
}

#[test]
fn header_rejects_skew_unknown_key_and_tamper() {
    let q: Vec<(String, String)> = vec![];
    let (auth, amzd) = sign_header(
        "GET",
        "s3.jkbase.app",
        "/b/k",
        &q,
        "UNSIGNED-PAYLOAD",
        KEY,
        SECRET,
        "us-east-1",
        NOW,
    );
    let h = hdrs(&amzd, "UNSIGNED-PAYLOAD");
    // Clock skew beyond 15 minutes.
    assert!(
        verify_header(
            "GET",
            "s3.jkbase.app",
            "/b/k",
            &q,
            &h,
            &auth,
            lookup,
            NOW + 1000
        )
        .is_err()
    );
    // Unknown access key.
    assert!(verify_header("GET", "s3.jkbase.app", "/b/k", &q, &h, &auth, |_| None, NOW).is_err());
    // Tamper a signed header value -> signature mismatch.
    let tampered = hdrs(&amzd, "deadbeef");
    assert!(
        verify_header(
            "GET",
            "s3.jkbase.app",
            "/b/k",
            &q,
            &tampered,
            &auth,
            lookup,
            NOW
        )
        .is_err()
    );
}

mod cross_vector {
    use super::*;
    // Fixed SigV4 vectors shared verbatim with the JS SDK test
    // (sdk/js/objectstore.test.mjs) so both implementations stay pinned to the same
    // canonicalisation — that equality is what makes JS-signed requests verify here.
    const NOW: u64 = 1_700_000_000;

    #[test]
    fn header_signature_is_stable() {
        let (auth, amzd) = sign_header(
            "GET",
            "s3.test",
            "/b/k",
            &[],
            "UNSIGNED-PAYLOAD",
            "AKID",
            "SECRET",
            "us-east-1",
            NOW,
        );
        assert_eq!(amzd, "20231114T221320Z");
        assert!(auth.ends_with(
            "Signature=0f0c7b988b19fb25857e216bac0116a054f0cb91696c0ae00e81bb06520cf115"
        ));
    }

    #[test]
    fn presign_signature_is_stable() {
        let url = presign(
            "GET",
            "s3.test",
            "/b/k",
            "AKID",
            "SECRET",
            "us-east-1",
            900,
            NOW,
        );
        assert!(url.ends_with(
            "X-Amz-Signature=67dfd03db2009a8216e3779a68cb239b0ba9579b44c4b3fe168cd0b0bab28614"
        ));
    }

    #[test]
    fn extra_signed_headers_match_the_aws_published_example() {
        // AWS's own "GET Object" SigV4 example (S3 API reference, "Examples: Signature
        // Calculations"): signs host;range;x-amz-content-sha256;x-amz-date.
        let (auth, amzd) = sign_header_with(
            "GET",
            "examplebucket.s3.amazonaws.com",
            "/test.txt",
            &[],
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            &[("range", "bytes=0-9")],
            "AKIAIOSFODNN7EXAMPLE",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            "us-east-1",
            1_369_353_600, // 2013-05-24T00:00:00Z
        );
        assert_eq!(amzd, "20130524T000000Z");
        assert_eq!(
            auth,
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, \
             SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, \
             Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
        // No extras: identical to the minimal signer (pinned above by its own vectors).
        let a = sign_header(
            "GET",
            "h",
            "/b/k",
            &[],
            "UNSIGNED-PAYLOAD",
            "A",
            "S",
            "r",
            7,
        );
        let b = sign_header_with(
            "GET",
            "h",
            "/b/k",
            &[],
            "UNSIGNED-PAYLOAD",
            &[],
            "A",
            "S",
            "r",
            7,
        );
        assert_eq!(a, b);
    }
}
