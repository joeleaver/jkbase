//! SES event JSON (the SNS `Message`) → [`ProviderEvent`].
//!
//! Attribution is by `mail.messageId` alone (P0-MAIL-9): the server looks up which send that id was
//! recorded for. `mail.tags`, `mail.headers`, the configuration-set name and every other field the
//! sending tenant could influence are never read for it — a tenant controls its own headers, and
//! a tag naming another project must not move an event there. (The poller reads SES's own
//! `ses:tenant` tag only to share its hand fairly, never to attribute: `events::share`.)
//!
//! Which events we act on:
//! - `Delivery`, `Bounce`, `Complaint`, `Reject`, `DeliveryDelay` → their own kinds.
//!   A `Complaint` whose feedback type says nobody complained (`not-spam`, `auth-failure`) → `None`.
//! - `Rendering Failure` → `Other`: the message was never sent, which the tenant's event log
//!   should show, but it touches no gate.
//! - `Send` → `None`: it only echoes our own submit, which the server already recorded.
//! - `Open`, `Click`, `Subscription` → `None`: jkbase doesn't enable tracking or SES-managed
//!   lists, so these only arrive if something is misconfigured, and they carry nothing we use.
//! - Anything else (a type AWS adds later, or the old format's `Received`) → `Other`, so it is
//!   recorded rather than silently lost; its name is bounded and must be plain printable ASCII.
//!
//! Both the event-publishing format (`eventType`) and the older notification format
//! (`notificationType`) are accepted: their `mail` / `bounce` / `complaint` / `delivery` bodies
//! have the same shape.

use jkbase_common::mail_edge::{ProviderEvent, ProviderEventKind};
use jkbase_common::mail_words::plain_words;
use serde_json::Value;
use std::collections::BTreeMap;

use super::SnsError;
use super::checks::parse_rfc3339;

/// Recipients kept per event; the rest are ignored. SES allows 50 per message, so a longer list is
/// already strange — bound the work instead of trusting the count.
pub const MAX_EVENT_RECIPIENTS: usize = 100;
/// Of what a recipient's server said, and of all of it together with whose words they are: the event
/// must fit into a request to the server beside its recipients.
const MAX_SAID: usize = 300;
const MAX_ALL_SAID: usize = 16 << 10;
/// RFC 5321's path limit; a longer "address" isn't one.
const MAX_ADDR: usize = 320;
const MAX_ID: usize = 256;
const MAX_TYPE_NAME: usize = 64;

fn bad(what: &str) -> SnsError {
    SnsError::Malformed(format!("SES event: {what}"))
}

/// What SES publishes, once, when a configuration set gains an SNS event destination (captured
/// verbatim from SES in the M2 live proof). Matched exactly: the one non-event message we accept.
/// Anything else that isn't an event is refused, so a format change SES makes shows up as refusals
/// in the log instead of events silently dropped.
pub const SES_TOPIC_VALIDATED: &str =
    "Successfully validated SNS topic for Amazon SES event publishing.";

/// Map an SES event (the SNS `Message`) to the protocol event. `Ok(None)` for types we don't act
/// on (see the module docs). `notification_id` is the SNS `MessageId`, the server's replay key.
pub fn parse_ses_event(
    notification_id: &str,
    message: &str,
) -> Result<Option<ProviderEvent>, SnsError> {
    if message == SES_TOPIC_VALIDATED {
        return Ok(None);
    }
    let v: Value = serde_json::from_str(message).map_err(|_| bad("not JSON"))?;
    let obj = v.as_object().ok_or_else(|| bad("not an object"))?;
    let ty = match (obj.get("eventType"), obj.get("notificationType")) {
        (Some(Value::String(t)), None) | (None, Some(Value::String(t))) => t.as_str(),
        // Both present is ambiguous: refuse rather than pick one.
        _ => return Err(bad("needs exactly one of eventType / notificationType")),
    };

    let mail = obj
        .get("mail")
        .and_then(Value::as_object)
        .ok_or_else(|| bad("no mail"))?;
    let provider_message_id = mail
        .get("messageId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= MAX_ID && s.bytes().all(|b| b.is_ascii_graphic()))
        .ok_or_else(|| bad("mail.messageId"))?
        .to_owned();
    let timestamp = mail
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339)
        .and_then(|t| u64::try_from(t).ok())
        .ok_or_else(|| bad("mail.timestamp"))?;

    let mut said = BTreeMap::new();
    let kind = match ty {
        "Delivery" => ProviderEventKind::Delivery {
            recipients: plain_list(section(obj, "delivery")?, "recipients")?,
        },
        "Bounce" => {
            let b = section(obj, "bounce")?;
            let permanent = match b.get("bounceType").and_then(Value::as_str) {
                Some(t) => t == "Permanent",
                None => return Err(bad("bounce.bounceType")),
            };
            said = what_was_said(b);
            ProviderEventKind::Bounce {
                permanent,
                recipients: object_list(b, "bouncedRecipients")?,
            }
        }
        "Complaint" => {
            let c = section(obj, "complaint")?;
            // Reports that arrive as complaints but in which nobody complained: the recipient
            // saying it *isn't* spam, and a receiver's SPF/DKIM/DMARC failure report. Any other
            // type, or none (it's optional), counts.
            if let Some("not-spam" | "auth-failure") =
                c.get("complaintFeedbackType").and_then(Value::as_str)
            {
                return Ok(None);
            }
            ProviderEventKind::Complaint {
                recipients: object_list(c, "complainedRecipients")?,
            }
        }
        "Reject" => ProviderEventKind::Reject,
        "DeliveryDelay" => ProviderEventKind::DeliveryDelay {
            recipients: object_list(section(obj, "deliveryDelay")?, "delayedRecipients")?,
        },
        "Send" | "Open" | "Click" | "Subscription" => return Ok(None),
        other => {
            if other.is_empty()
                || other.len() > MAX_TYPE_NAME
                || !other.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
            {
                return Err(bad("event type"));
            }
            ProviderEventKind::Other {
                name: other.to_owned(),
            }
        }
    };
    Ok(Some(ProviderEvent {
        notification_id: notification_id.to_owned(),
        provider_message_id,
        kind,
        timestamp,
        said,
    }))
}

fn section<'a>(
    obj: &'a serde_json::Map<String, Value>,
    key: &str,
) -> Result<&'a serde_json::Map<String, Value>, SnsError> {
    obj.get(key)
        .and_then(Value::as_object)
        .ok_or_else(|| bad(key))
}

fn addr(v: Option<&Value>, what: &str) -> Result<String, SnsError> {
    v.and_then(Value::as_str)
        .filter(|s| {
            !s.is_empty() && s.len() <= MAX_ADDR && !s.bytes().any(|b| b.is_ascii_control())
        })
        .map(str::to_owned)
        .ok_or_else(|| bad(what))
}

/// `[ "a@x", … ]` (delivery.recipients), first [`MAX_EVENT_RECIPIENTS`] only.
fn plain_list(sec: &serde_json::Map<String, Value>, key: &str) -> Result<Vec<String>, SnsError> {
    let arr = sec
        .get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| bad(key))?;
    arr.iter()
        .take(MAX_EVENT_RECIPIENTS)
        .map(|v| addr(Some(v), key))
        .collect()
}

/// `[ { "emailAddress": "a@x", … }, … ]`, first [`MAX_EVENT_RECIPIENTS`] only.
fn object_list(sec: &serde_json::Map<String, Value>, key: &str) -> Result<Vec<String>, SnsError> {
    let arr = sec
        .get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| bad(key))?;
    arr.iter()
        .take(MAX_EVENT_RECIPIENTS)
        .map(|v| addr(v.get("emailAddress"), key))
        .collect()
}

/// What each recipient's server said, or its status code alone. Any of it may be missing: that takes
/// nothing from the bounce.
fn what_was_said(bounce: &serde_json::Map<String, Value>) -> BTreeMap<String, String> {
    let mut said = BTreeMap::new();
    let mut left = MAX_ALL_SAID;
    let all = bounce.get("bouncedRecipients").and_then(Value::as_array);
    for r in all.into_iter().flatten().take(MAX_EVENT_RECIPIENTS) {
        let words = ["diagnosticCode", "status"]
            .iter()
            .filter_map(|k| r.get(k)?.as_str())
            .map(|s| plain_words(s, MAX_SAID))
            .find(|s| !s.is_empty());
        let (Ok(whose), Some(words)) = (addr(r.get("emailAddress"), "emailAddress"), words) else {
            continue;
        };
        // An address may double in JSON.
        let Some(rest) = left.checked_sub(2 * whose.len() + words.len() + 8) else {
            break;
        };
        left = rest;
        said.entry(whose).or_insert(words);
    }
    said
}

#[cfg(test)]
mod tests {
    use super::*;

    /// "Not spam" and authentication reports come as complaints; nobody complained in either.
    /// The rest count, including a type AWS adds later and none at all.
    #[test]
    fn only_real_complaints_count() {
        let parse = |ty: &str| {
            let m = format!(
                r#"{{"eventType":"Complaint","mail":{{"timestamp":"2025-12-15T10:00:00Z","messageId":"m"}},
                "complaint":{{{ty}"complainedRecipients":[{{"emailAddress":"a@x.example"}}]}}}}"#
            );
            parse_ses_event("n", &m).unwrap()
        };
        let typed = |t: &str| parse(&format!(r#""complaintFeedbackType":"{t}","#));
        assert_eq!(typed("not-spam"), None);
        assert_eq!(typed("auth-failure"), None);
        for ev in [
            typed("abuse"),
            typed("fraud"),
            typed("virus"),
            typed("other"),
            typed("new-thing"),
            parse(""),
            parse(r#""complaintFeedbackType":null,"#),
        ] {
            assert!(
                matches!(&ev, Some(e) if matches!(e.kind, ProviderEventKind::Complaint { .. })),
                "{ev:?}"
            );
        }
    }

    const TS: u64 = 1_765_792_800; // 2025-12-15T10:00:00Z

    fn ev(msg: &str) -> ProviderEvent {
        parse_ses_event("n-1", msg).unwrap().unwrap()
    }

    /// Whose words they are, made plain; and however much a server says, the event stays small enough
    /// to be passed on.
    #[test]
    fn what_a_server_said_goes_along() {
        let bounce = |recipients: Value| {
            let m = serde_json::json!({
                "eventType": "Bounce",
                "mail": {"timestamp": "2025-12-15T10:00:00Z", "messageId": "m"},
                "bounce": {"bounceType": "Permanent", "bouncedRecipients": recipients},
            });
            ev(&m.to_string())
        };
        let e = bounce(serde_json::json!([
            {"emailAddress": "a@x.example", "status": "5.1.1",
             "diagnosticCode": "smtp; 550 no\r\nBcc: v@x.example"},
            {"emailAddress": "b@x.example", "status": "5.2.2"},
            {"emailAddress": "c@x.example", "diagnosticCode": 7},
            {"emailAddress": "d@x.example", "diagnosticCode": " \n", "status": "4.0.0"},
        ]));
        let said: Vec<_> = e.said.iter().map(|(r, s)| (&r[..1], &s[..])).collect();
        let should = [
            ("a", "smtp; 550 no Bcc: v@x.example"),
            ("b", "5.2.2"),
            ("d", "4.0.0"),
        ];
        assert_eq!(said, should);

        let long = "\"\\\u{fc}".repeat(5000);
        let many: Vec<Value> = (0..200)
            .map(|i| {
                let who = format!("{i}{}@x.example", "a".repeat(240));
                serde_json::json!({"emailAddress": who, "diagnosticCode": long})
            })
            .collect();
        let e = bounce(many.into());
        let ProviderEventKind::Bounce { recipients, .. } = &e.kind else {
            panic!()
        };
        assert_eq!(recipients.len(), MAX_EVENT_RECIPIENTS);
        assert!(!e.said.is_empty());
        assert!(serde_json::to_vec(&e).unwrap().len() < 60 << 10);
    }

    #[test]
    fn bounce_event_publishing() {
        let msg = r#"{
          "eventType": "Bounce",
          "bounce": {
            "feedbackId": "0100017e-feedback",
            "bounceType": "Permanent",
            "bounceSubType": "General",
            "bouncedRecipients": [
              {"emailAddress": "recipient@example.com", "action": "failed", "status": "5.1.1",
               "diagnosticCode": "smtp; 550 5.1.1 user unknown"}
            ],
            "timestamp": "2025-12-15T10:00:01.000Z",
            "reportingMTA": "dns; email.example.com"
          },
          "mail": {
            "timestamp": "2025-12-15T10:00:00.000Z",
            "source": "Sender Name <sender@example.com>",
            "sourceArn": "arn:aws:ses:ca-central-1:123456789012:identity/example.com",
            "sendingAccountId": "123456789012",
            "messageId": "0100017e-1234-abcd-0000-000000000000-000000",
            "destination": ["recipient@example.com"],
            "headersTruncated": false,
            "tags": {"ses:configuration-set": ["prj-victim-tx"], "project": ["victim"]}
          }
        }"#;
        let e = ev(msg);
        assert_eq!(e.notification_id, "n-1");
        assert_eq!(
            e.provider_message_id,
            "0100017e-1234-abcd-0000-000000000000-000000"
        );
        assert_eq!(e.timestamp, TS);
        assert_eq!(
            e.kind,
            ProviderEventKind::Bounce {
                permanent: true,
                recipients: vec!["recipient@example.com".into()]
            }
        );
        assert_eq!(
            e.said["recipient@example.com"],
            "smtp; 550 5.1.1 user unknown"
        );
        let transient = msg.replace("\"Permanent\"", "\"Transient\"");
        assert!(matches!(
            ev(&transient).kind,
            ProviderEventKind::Bounce {
                permanent: false,
                ..
            }
        ));
        let undetermined = msg.replace("\"Permanent\"", "\"Undetermined\"");
        assert!(matches!(
            ev(&undetermined).kind,
            ProviderEventKind::Bounce {
                permanent: false,
                ..
            }
        ));
    }

    #[test]
    fn complaint_old_notification_format() {
        let msg = r#"{
          "notificationType": "Complaint",
          "complaint": {
            "userAgent": "AnyCompany Feedback Loop (V0.01)",
            "complainedRecipients": [{"emailAddress": "recipient@example.com"}],
            "complaintFeedbackType": "abuse",
            "arrivalDate": "2025-12-15T10:00:05.000Z",
            "timestamp": "2025-12-15T10:00:06.000Z",
            "feedbackId": "0100017e-complaint"
          },
          "mail": {
            "timestamp": "2025-12-15T10:00:00.000Z",
            "messageId": "0100017e-aaaa",
            "source": "sender@example.com",
            "destination": ["recipient@example.com"]
          }
        }"#;
        let e = ev(msg);
        assert_eq!(e.provider_message_id, "0100017e-aaaa");
        assert_eq!(
            e.kind,
            ProviderEventKind::Complaint {
                recipients: vec!["recipient@example.com".into()]
            }
        );
    }

    #[test]
    fn delivery_delay_reject_rendering() {
        let d = ev(
            r#"{"eventType":"Delivery","mail":{"timestamp":"2025-12-15T10:00:00Z","messageId":"m1"},
            "delivery":{"timestamp":"2025-12-15T10:00:02Z","processingTimeMillis":546,
            "recipients":["a@example.com","b@example.com"],"smtpResponse":"250 ok","reportingMTA":"a8-70.smtp-out.amazonses.com"}}"#,
        );
        assert_eq!(
            d.kind,
            ProviderEventKind::Delivery {
                recipients: vec!["a@example.com".into(), "b@example.com".into()]
            }
        );
        let dd = ev(
            r#"{"eventType":"DeliveryDelay","mail":{"timestamp":"2025-12-15T10:00:00Z","messageId":"m2"},
            "deliveryDelay":{"timestamp":"2025-12-15T11:00:00Z","delayType":"TransientCommunicationFailure",
            "expirationTime":"2025-12-16T10:00:00Z","delayedRecipients":[{"emailAddress":"c@example.com",
            "status":"4.4.1","diagnosticCode":"smtp; 421 4.4.1 Unable to connect"}]}}"#,
        );
        assert_eq!(
            dd.kind,
            ProviderEventKind::DeliveryDelay {
                recipients: vec!["c@example.com".into()]
            }
        );
        let rj = ev(
            r#"{"eventType":"Reject","mail":{"timestamp":"2025-12-15T10:00:00Z","messageId":"m3"},
            "reject":{"reason":"Bad content"}}"#,
        );
        assert_eq!(rj.kind, ProviderEventKind::Reject);
        let rf = ev(
            r#"{"eventType":"Rendering Failure","mail":{"timestamp":"2025-12-15T10:00:00Z","messageId":"m4"},
            "failure":{"errorMessage":"Attribute 'name' is not present","templateName":"t"}}"#,
        );
        assert_eq!(
            rf.kind,
            ProviderEventKind::Other {
                name: "Rendering Failure".into()
            }
        );
    }

    #[test]
    fn ignored_types() {
        for t in ["Send", "Open", "Click", "Subscription"] {
            let m = format!(
                r#"{{"eventType":"{t}","mail":{{"timestamp":"2025-12-15T10:00:00Z","messageId":"m"}}}}"#
            );
            assert_eq!(parse_ses_event("n", &m).unwrap(), None, "{t}");
        }
    }

    #[test]
    fn topic_validation_notice_is_ignored_exactly() {
        assert_eq!(parse_ses_event("n", SES_TOPIC_VALIDATED).unwrap(), None);
        // Only that exact text: anything near it is refused, not quietly acknowledged.
        for m in [
            "Successfully validated SNS topic for Amazon SES event publishing",
            "Successfully validated SNS topic for Amazon SES event publishing.\n",
            " Successfully validated SNS topic for Amazon SES event publishing.",
            "successfully validated SNS topic for Amazon SES event publishing.",
            "Successfully validated SNS topic for Amazon SES event publishing. Bounce",
            "\"Successfully validated SNS topic for Amazon SES event publishing.\"",
        ] {
            assert!(
                matches!(parse_ses_event("n", m), Err(SnsError::Malformed(_))),
                "{m:?}"
            );
        }
    }

    #[test]
    fn refuses_malformed() {
        for m in [
            "not json",
            "[]",
            r#"{"mail":{"timestamp":"2025-12-15T10:00:00Z","messageId":"m"}}"#,
            r#"{"eventType":"Bounce","notificationType":"Bounce","mail":{"timestamp":"2025-12-15T10:00:00Z","messageId":"m"},"bounce":{"bounceType":"Permanent","bouncedRecipients":[]}}"#,
            r#"{"eventType":"Bounce","mail":{"timestamp":"2025-12-15T10:00:00Z"},"bounce":{"bounceType":"Permanent","bouncedRecipients":[]}}"#,
            r#"{"eventType":"Bounce","mail":{"timestamp":"never","messageId":"m"},"bounce":{"bounceType":"Permanent","bouncedRecipients":[]}}"#,
            r#"{"eventType":"Bounce","mail":{"timestamp":"2025-12-15T10:00:00Z","messageId":"m"},"bounce":{"bouncedRecipients":[]}}"#,
            r#"{"eventType":"Complaint","mail":{"timestamp":"2025-12-15T10:00:00Z","messageId":"m"},"complaint":{"complainedRecipients":[{"emailAddress":7}]}}"#,
            r#"{"eventType":"Delivery","mail":{"timestamp":"2025-12-15T10:00:00Z","messageId":"m"}}"#,
            r#"{"eventType":"Bad\u0000Type","mail":{"timestamp":"2025-12-15T10:00:00Z","messageId":"m"}}"#,
            r#"{"eventType":"Delivery","mail":{"timestamp":"2025-12-15T10:00:00Z","messageId":"has space"},"delivery":{"recipients":[]}}"#,
        ] {
            assert!(
                matches!(parse_ses_event("n", m), Err(SnsError::Malformed(_))),
                "{m}"
            );
        }
    }

    #[test]
    fn attribution_ignores_tags_and_bounds_recipients() {
        let many: Vec<String> = (0..150)
            .map(|i| format!(r#"{{"emailAddress":"r{i}@example.com"}}"#))
            .collect();
        let m = format!(
            r#"{{"eventType":"Complaint","mail":{{"timestamp":"2025-12-15T10:00:00Z","messageId":"mine",
              "tags":{{"messageId":["theirs"],"jkbase-project":["victim"]}},
              "headers":[{{"name":"X-Jkbase-Project","value":"victim"}}]}},
              "complaint":{{"complainedRecipients":[{}]}}}}"#,
            many.join(",")
        );
        let e = ev(&m);
        assert_eq!(e.provider_message_id, "mine");
        let ProviderEventKind::Complaint { recipients } = e.kind else {
            panic!()
        };
        assert_eq!(recipients.len(), MAX_EVENT_RECIPIENTS);
        assert_eq!(recipients[99], "r99@example.com");
    }

    #[test]
    fn unknown_type_is_recorded() {
        let e = ev(
            r#"{"notificationType":"Received","mail":{"timestamp":"2025-12-15T10:00:00Z","messageId":"m"}}"#,
        );
        assert_eq!(
            e.kind,
            ProviderEventKind::Other {
                name: "Received".into()
            }
        );
    }
}
