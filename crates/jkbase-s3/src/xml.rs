//! The little XML we read (listings, retention, errors, multipart) and write (retention,
//! multipart completion). Read with a real parser (`quick-xml`), matching elements by local
//! name, so namespaces and attributes providers add don't matter. Text is unescaped.

use quick_xml::Reader;
use quick_xml::events::Event;
use std::collections::HashMap;

/// Text of the first element named `name` anywhere in `xml`.
pub(crate) fn first_text(xml: &str, name: &str) -> Option<String> {
    let mut r = Reader::from_str(xml);
    let mut inside = false;
    let mut text = String::new();
    loop {
        match r.read_event().ok()? {
            Event::Start(e) if e.local_name().as_ref() == name => {
                inside = true;
                text.clear();
            }
            Event::Text(t) if inside => text.push_str(&t),
            Event::GeneralRef(g) if inside => text.push_str(&resolve(&g)?),
            Event::CData(c) if inside => text.push_str(&c),
            Event::End(e) if inside && e.local_name().as_ref() == name => {
                return Some(text);
            }
            Event::Empty(e) if e.local_name().as_ref() == name => {
                return Some(String::new());
            }
            Event::Eof => return None,
            _ => {}
        }
    }
}

fn resolve(entity: &str) -> Option<String> {
    Some(match entity {
        "amp" => "&".into(),
        "lt" => "<".into(),
        "gt" => ">".into(),
        "quot" => "\"".into(),
        "apos" => "'".into(),
        e if e.starts_with("#x") => {
            char::from_u32(u32::from_str_radix(&e[2..], 16).ok()?)?.to_string()
        }
        e if e.starts_with('#') => char::from_u32(e[1..].parse().ok()?)?.to_string(),
        _ => return None,
    })
}

/// Refuse anything but one whole `root` document: another root (an HTML page, an `<Error>`),
/// nothing at all, a body cut off before the root closes, or text or elements beside it.
/// [`records`] and [`first_text`] find what is there; only this says nothing was left out.
pub(crate) fn whole_document(xml: &str, root: &str) -> Result<(), String> {
    let mut r = Reader::from_str(xml);
    let (mut depth, mut seen) = (0usize, false);
    loop {
        match r.read_event().map_err(|e| format!("bad xml: {e}"))? {
            Event::Start(e) => {
                if depth == 0 && (seen || e.local_name().as_ref() != root) {
                    return Err(format!("not a {root} document"));
                }
                seen = true;
                depth += 1;
            }
            Event::End(_) => depth = depth.saturating_sub(1),
            Event::Empty(_) if depth == 0 => return Err(format!("not a {root} document")),
            Event::Text(t) if depth == 0 && !t.bytes().all(|b| b.is_ascii_whitespace()) => {
                return Err(format!("text outside the {root} document"));
            }
            Event::Eof if seen && depth == 0 => return Ok(()),
            Event::Eof => return Err(format!("no whole {root} document")),
            _ => {}
        }
    }
}

/// One record element: its local name and the text of each direct child (by local name).
#[derive(Debug, Default)]
pub(crate) struct Record {
    pub name: String,
    pub fields: HashMap<String, String>,
}

impl Record {
    pub fn get(&self, k: &str) -> Option<&str> {
        self.fields.get(k).map(String::as_str)
    }
}

/// Every element whose local name is in `names`, in document order, with its children's
/// text. Children's own children are flattened into the child's text (unused here).
pub(crate) fn records(xml: &str, names: &[&str]) -> Result<Vec<Record>, String> {
    let mut r = Reader::from_str(xml);
    let mut out = Vec::new();
    let mut cur: Option<Record> = None;
    let mut depth = 0usize; // depth inside the current record
    let mut field: Option<String> = None;
    let mut text = String::new();
    loop {
        let ev = r.read_event().map_err(|e| format!("bad xml: {e}"))?;
        match ev {
            Event::Start(e) => {
                let local = e.local_name().as_ref().to_owned();
                match cur {
                    None if names.contains(&local.as_str()) => {
                        cur = Some(Record {
                            name: local,
                            ..Default::default()
                        });
                        depth = 0;
                    }
                    Some(_) => {
                        depth += 1;
                        if depth == 1 {
                            field = Some(local);
                            text.clear();
                        }
                    }
                    None => {}
                }
            }
            Event::Empty(e) => {
                if let Some(rec) = cur.as_mut().filter(|_| depth == 0) {
                    let local = e.local_name().as_ref().to_owned();
                    rec.fields.insert(local, String::new());
                }
            }
            Event::Text(t) if field.is_some() => text.push_str(&t),
            Event::GeneralRef(g) if field.is_some() => {
                text.push_str(&resolve(&g).ok_or_else(|| format!("unknown entity &{};", &*g))?)
            }
            Event::CData(c) if field.is_some() => text.push_str(&c),
            Event::End(_) => match (&mut cur, depth) {
                (Some(_), 0) => out.push(cur.take().expect("checked")),
                (Some(rec), d) => {
                    if d == 1
                        && let Some(f) = field.take()
                    {
                        rec.fields.insert(f, std::mem::take(&mut text));
                    }
                    depth -= 1;
                }
                (None, _) => {}
            },
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(out)
}

/// Escape text for an element body we write.
pub(crate) fn escape(s: &str) -> String {
    quick_xml::escape::escape(s).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_records_with_namespaces_entities_and_order() {
        let x = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListVersionsResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Name>b</Name>
<IsTruncated>false</IsTruncated>
<Version><Key>a&amp;b</Key><VersionId>v1</VersionId><IsLatest>true</IsLatest>
<Owner><ID>x</ID><DisplayName>y</DisplayName></Owner><Size>10</Size></Version>
<DeleteMarker><Key>c</Key><VersionId>v2</VersionId><IsLatest>true</IsLatest></DeleteMarker>
<Version><Key>d</Key><VersionId>v3</VersionId><Size>0</Size></Version>
</ListVersionsResult>"#;
        let recs = records(x, &["Version", "DeleteMarker"]).unwrap();
        let got: Vec<_> = recs
            .iter()
            .map(|r| (r.name.as_str(), r.get("Key").unwrap()))
            .collect();
        assert_eq!(
            got,
            [("Version", "a&b"), ("DeleteMarker", "c"), ("Version", "d")]
        );
        assert_eq!(recs[0].get("Size"), Some("10"));
        assert_eq!(recs[0].get("VersionId"), Some("v1"));
        assert_eq!(first_text(x, "IsTruncated").as_deref(), Some("false"));
        assert_eq!(first_text(x, "Nope"), None);
        assert!(records("<a><b></a>", &["b"]).is_err());
    }

    #[test]
    fn only_a_whole_document_of_the_root_passes() {
        let ok = "<?xml version=\"1.0\"?>\n<x:R xmlns:x=\"u\"><a/><b>t</b></x:R>\n";
        whole_document(ok, "R").unwrap();
        for bad in [
            "",
            "  ",
            "plain text",
            "<R/>",
            "<R><a>t</a>",
            "<R><a>",
            "<Q></Q>",
            "<Q><R></R></Q>",
            "<R></R><R></R>",
            "<R></R>more",
        ] {
            assert!(whole_document(bad, "R").is_err(), "{bad:?}");
        }
    }

    #[test]
    fn error_bodies_parse() {
        let x = "<Error><Code>AccessDenied</Code><Message>no &lt;way&gt;</Message></Error>";
        assert_eq!(first_text(x, "Code").as_deref(), Some("AccessDenied"));
        assert_eq!(first_text(x, "Message").as_deref(), Some("no <way>"));
        assert_eq!(escape("a<&>"), "a&lt;&amp;&gt;");
        // A bare `\r` would be read back as `\n`.
        assert_eq!(escape("a\r\n"), "a&#13;\n");
    }

    /// A key is its bytes: nothing is trimmed and no line end is rewritten, in text or CDATA.
    #[test]
    fn text_and_cdata_come_through_as_sent() {
        let x = "<R><V><Key> a\r\nb\r </Key></V><V><Key><![CDATA[ <&\r\n> ]]></Key></V></R>";
        let recs = records(x, &["V"]).unwrap();
        assert_eq!(recs[0].get("Key"), Some(" a\r\nb\r "));
        assert_eq!(recs[1].get("Key"), Some(" <&\r\n> "));
        assert_eq!(first_text(x, "Key").as_deref(), Some(" a\r\nb\r "));
        whole_document("<R></R>\r\n", "R").unwrap();
    }

    #[test]
    fn a_broken_or_unknown_entity_is_refused() {
        for text in ["&", "&amp", "a & b", "&;", "&nope;", "&#;", "&#x110000;"] {
            let x = format!("<R><V><Key>{text}</Key></V></R>");
            assert!(records(&x, &["V"]).is_err(), "{text}");
            assert_eq!(first_text(&x, "Key"), None, "{text}");
        }
    }

    #[test]
    fn an_etag_is_read_however_its_quotes_are_written() {
        for etag in [
            "&quot;abc-2&quot;",
            "&#34;abc-2&#34;",
            "&#x22;abc-2&#x22;",
            "<![CDATA[\"abc-2\"]]>",
        ] {
            let x = format!("<R><V><ETag>{etag}</ETag></V></R>");
            let recs = records(&x, &["V"]).unwrap();
            assert_eq!(recs[0].get("ETag"), Some("\"abc-2\""), "{etag}");
            assert_eq!(
                first_text(&x, "ETag").as_deref(),
                Some("\"abc-2\""),
                "{etag}"
            );
        }
    }
}
