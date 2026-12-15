//! Shape checks for the strings an SNS body hands us before anything is fetched: the configured
//! region and topic, the signing-cert URL, the subscribe URL and the timestamp.
//!
//! The URLs are checked by exact byte comparison against a prefix we build ourselves, never by a
//! URL parser: parsers normalise (case, percent-encoding, `\`, default ports, userinfo) and every
//! normalisation is a place where "the host we checked" and "the host we connect to" can differ.

/// How far an SNS `Timestamp` may be from now, either way (§4(e)).
pub const MAX_SKEW_SECS: i64 = 3600;

/// `us-east-1`, `ap-southeast-2`, `us-gov-west-1`: lowercase alpha groups then a number. Only the
/// `aws` partition — the cert host is pinned to `amazonaws.com`, so a `cn-` region (whose SNS host
/// is `amazonaws.com.cn`) is refused rather than half-supported.
pub fn valid_region(r: &str) -> bool {
    let parts: Vec<&str> = r.split('-').collect();
    r.len() <= 32
        && parts.len() >= 3
        && !r.starts_with("cn-")
        && parts[..parts.len() - 1]
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_lowercase()))
        && parts[parts.len() - 1].len() <= 2
        && !parts[parts.len() - 1].is_empty()
        && parts[parts.len() - 1].bytes().all(|b| b.is_ascii_digit())
}

/// `arn:aws:sns:<region>:<12-digit account>:<name>`, the region being the configured one (SNS
/// signs with a cert from the topic's own region, so a mismatch could never verify anyway).
pub fn valid_topic_arn(arn: &str, region: &str) -> bool {
    let Some(rest) = arn.strip_prefix("arn:aws:sns:") else {
        return false;
    };
    let Some(rest) = rest.strip_prefix(region).and_then(|r| r.strip_prefix(':')) else {
        return false;
    };
    let Some((account, name)) = rest.split_once(':') else {
        return false;
    };
    account.len() == 12
        && account.bytes().all(|b| b.is_ascii_digit())
        && !name.is_empty()
        && name.len() <= 256
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
}

fn sns_origin(region: &str) -> String {
    format!("https://sns.{region}.amazonaws.com/")
}

/// `^https://sns\.<region>\.amazonaws\.com/[^/?#]+\.pem$`, and stricter: the file name may hold
/// only `[A-Za-z0-9._-]` (real ones are `SimpleNotificationService-<hex>.pem`), so `%`, `@`, `\`,
/// `;`, whitespace and anything else a fetcher might reinterpret never reach it.
pub fn valid_cert_url(url: &str, region: &str) -> bool {
    let Some(file) = url.strip_prefix(sns_origin(region).as_str()) else {
        return false;
    };
    file.len() > ".pem".len()
        && file.len() <= 128
        && file.ends_with(".pem")
        && file
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// `https://sns.<region>.amazonaws.com/` + a path we don't interpret (it's SNS's). The prefix
/// fixes scheme, host and the absence of userinfo and port; the rest may not hold controls or
/// whitespace (WHATWG parsers strip tab/LF mid-URL) or a backslash (parsed as `/`).
pub fn valid_subscribe_url(url: &str, region: &str) -> bool {
    let Some(rest) = url.strip_prefix(sns_origin(region).as_str()) else {
        return false;
    };
    url.len() <= 2048 && rest.bytes().all(|b| b.is_ascii_graphic() && b != b'\\')
}

/// Parse an RFC 3339 `Timestamp` to unix seconds and check it's within [`MAX_SKEW_SECS`] of now.
/// `None` if it doesn't parse.
pub fn fresh(ts: &str, now_unix: u64) -> Option<bool> {
    let t = parse_rfc3339(ts)?;
    let now = i64::try_from(now_unix).ok()?;
    Some((t - now).abs() <= MAX_SKEW_SECS)
}

/// RFC 3339 → unix seconds (sub-second part dropped).
pub fn parse_rfc3339(ts: &str) -> Option<i64> {
    if ts.len() > 40 {
        return None;
    }
    chrono::DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|t| t.timestamp())
}

#[cfg(test)]
mod tests {
    use super::*;

    const R: &str = "ca-central-1";

    #[test]
    fn regions() {
        for ok in [
            "us-east-1",
            "ca-central-1",
            "ap-southeast-2",
            "us-gov-west-1",
        ] {
            assert!(valid_region(ok), "{ok}");
        }
        for bad in [
            "",
            "us-east",
            "US-EAST-1",
            "us-east-1.",
            "us--1",
            "cn-north-1",
            "us-east-1/x",
            "a-b-123",
        ] {
            assert!(!valid_region(bad), "{bad}");
        }
    }

    #[test]
    fn topic_arns() {
        assert!(valid_topic_arn(
            "arn:aws:sns:ca-central-1:123456789012:jk-mail-events",
            R
        ));
        for bad in [
            "arn:aws:sns:us-east-1:123456789012:jk-mail-events",
            "arn:aws:sns:ca-central-1:12345678901:t",
            "arn:aws:sns:ca-central-1:123456789012:",
            "arn:aws:sns:ca-central-1:123456789012:a:b",
            "arn:aws-cn:sns:ca-central-1:123456789012:t",
            "arn:aws:sqs:ca-central-1:123456789012:t",
            "arn:aws:sns:ca-central-1:123456789012:t\n",
        ] {
            assert!(!valid_topic_arn(bad, R), "{bad:?}");
        }
    }

    #[test]
    fn cert_urls() {
        let good = "https://sns.ca-central-1.amazonaws.com/SimpleNotificationService-9c6465fa7f48f5cacd23014631ec1136.pem";
        assert!(valid_cert_url(good, R));
        for bad in [
            // wrong region, scheme, case
            "https://sns.us-east-1.amazonaws.com/SimpleNotificationService-x.pem",
            "http://sns.ca-central-1.amazonaws.com/SimpleNotificationService-x.pem",
            "HTTPS://sns.ca-central-1.amazonaws.com/SimpleNotificationService-x.pem",
            "https://SNS.ca-central-1.amazonaws.com/SimpleNotificationService-x.pem",
            // userinfo, port, look-alike hosts
            "https://evil.com@sns.ca-central-1.amazonaws.com/x.pem",
            "https://sns.ca-central-1.amazonaws.com@evil.com/x.pem",
            "https://sns.ca-central-1.amazonaws.com:443/x.pem",
            "https://sns.ca-central-1.amazonaws.com.evil.com/x.pem",
            "https://sns.ca-central-1.amazonaws.com.evil.com/sns.ca-central-1.amazonaws.com/x.pem",
            "https://xsns.ca-central-1.amazonaws.com/x.pem",
            // path, query, fragment, encodings
            "https://sns.ca-central-1.amazonaws.com/a/x.pem",
            "https://sns.ca-central-1.amazonaws.com/x.pem?y",
            "https://sns.ca-central-1.amazonaws.com/x.pem#y",
            "https://sns.ca-central-1.amazonaws.com/x.pem/",
            "https://sns.ca-central-1.amazonaws.com/%2e%2e%2fx.pem",
            "https://sns.ca-central-1.amazonaws.com/..%2Fx.pem",
            "https://sns.ca-central-1.amazonaws.com/x\\y.pem",
            "https://sns.ca-central-1.amazonaws.com/x .pem",
            "https://sns.ca-central-1.amazonaws.com/.pem",
            "https://sns.ca-central-1.amazonaws.com/x.PEM",
            "https://sns.ca-central-1.amazonaws.com/x.pem\n",
            " https://sns.ca-central-1.amazonaws.com/x.pem",
            "https://sns.ca-central-1.amazonaws.com/",
        ] {
            assert!(!valid_cert_url(bad, R), "{bad:?}");
        }
    }

    #[test]
    fn subscribe_urls() {
        assert!(valid_subscribe_url(
            "https://sns.ca-central-1.amazonaws.com/?Action=ConfirmSubscription&TopicArn=arn:aws:sns:ca-central-1:123456789012:t&Token=2336412f37",
            R
        ));
        for bad in [
            "https://sns.ca-central-1.amazonaws.com.evil.com/?Action=ConfirmSubscription",
            "https://evil@sns.ca-central-1.amazonaws.com/",
            "https://sns.ca-central-1.amazonaws.com:8443/",
            "http://sns.ca-central-1.amazonaws.com/",
            "https://169.254.169.254/latest/meta-data/",
            "https://sns.us-east-1.amazonaws.com/?Action=ConfirmSubscription",
            "https://sns.ca-central-1.amazonaws.com/\\\\evil.com/",
            "https://sns.ca-central-1.amazonaws.com/a\tb",
            "https://sns.ca-central-1.amazonaws.com",
        ] {
            assert!(!valid_subscribe_url(bad, R), "{bad:?}");
        }
    }

    #[test]
    fn freshness() {
        let now = parse_rfc3339("2026-12-15T10:00:00.000Z").unwrap() as u64;
        assert_eq!(fresh("2026-12-15T10:00:00.000Z", now), Some(true));
        assert_eq!(fresh("2026-12-15T09:00:00.000Z", now), Some(true));
        assert_eq!(fresh("2026-12-15T08:59:59.999Z", now), Some(false));
        assert_eq!(fresh("2026-12-15T11:00:01Z", now), Some(false));
        assert_eq!(fresh("2026-12-15T05:30:00-05:00", now), Some(true));
        assert_eq!(fresh("2026-12-15 10:00:00", now), None);
        assert_eq!(fresh("yesterday", now), None);
    }
}
