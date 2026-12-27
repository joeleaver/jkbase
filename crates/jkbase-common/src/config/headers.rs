//! `[hosting.headers]` / `[sites.<name>.headers]`: response headers as written, in
//! `jkbase.toml` and in the `_sites.json` it becomes. Only the shape and the number of them are
//! held here; which names, values and paths are allowed, and which rule wins, is
//! `jkbase_routing::headers`, applied at deploy and again by whoever serves the site.

use serde::de::{Error, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{BTreeMap, btree_map::Entry};
use std::fmt;

/// Most header lines one site may declare, over all its paths. Below hyper's 100 headers per
/// message with room for the platform's own.
pub const MAX_HEADERS: usize = 64;
/// Most paths with headers of their own.
pub const MAX_HEADER_PATHS: usize = 32;

/// The key `toml` gives a date when it is read as a map.
const TOML_DATE: &str = "$__toml_private_datetime";

/// `"Header-Name" = "value"` for the whole site, `"/path" = { "Header-Name" = "value" }` for part
/// of it. A header name can't contain `/`, so a key is never both.
///
/// TENANT input that the shared proxy parses per request: the only way to a non-empty one is
/// `Deserialize`, which stops at the first entry over [`MAX_HEADERS`] / [`MAX_HEADER_PATHS`] and
/// at a repeated key (JSON allows them), so [`Self::size`] misses nothing that was there to parse.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct HeadersConfig(BTreeMap<String, HeaderSetting>);

impl HeadersConfig {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &HeaderSetting)> {
        self.0.iter()
    }

    /// How many headers and paths there are, and the bytes of all their names, values and paths:
    /// what reading them costs whoever serves the site.
    pub fn size(&self) -> (usize, usize) {
        let (mut entries, mut bytes) = (0, 0);
        for (key, setting) in &self.0 {
            entries += 1;
            bytes += key.len();
            match setting {
                HeaderSetting::Value(value) => bytes += value.len(),
                HeaderSetting::Path(headers) => {
                    entries += headers.len();
                    bytes += headers
                        .iter()
                        .map(|(n, v)| n.len() + v.len())
                        .sum::<usize>();
                }
            }
        }
        (entries, bytes)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum HeaderSetting {
    Value(String),
    Path(BTreeMap<String, String>),
}

impl HeaderSetting {
    fn count(&self) -> usize {
        match self {
            Self::Value(_) => 1,
            Self::Path(headers) => headers.len(),
        }
    }
}

/// Put one entry in: refused when its key is there already, or is `toml`'s stand-in for a date.
fn add<T, E: Error>(map: &mut BTreeMap<String, T>, key: String, value: T) -> Result<(), E> {
    if key == TOML_DATE {
        return Err(E::custom(
            "a date is not a header value or a table of headers: quote it",
        ));
    }
    match map.entry(key) {
        Entry::Vacant(e) => {
            e.insert(value);
            Ok(())
        }
        Entry::Occupied(e) => {
            let key: String = e.key().chars().take(80).collect();
            Err(E::custom(format_args!("{key:?} is given twice")))
        }
    }
}

fn too_many_headers<E: Error>() -> E {
    E::custom(format_args!(
        "more than the {MAX_HEADERS} headers allowed for one site"
    ))
}

impl<'de> Deserialize<'de> for HeadersConfig {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = HeadersConfig;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a table of headers")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut out = BTreeMap::new();
                let (mut headers, mut paths) = (0, 0);
                while let Some((key, setting)) = map.next_entry::<String, HeaderSetting>()? {
                    headers += setting.count();
                    paths += usize::from(matches!(setting, HeaderSetting::Path(_)));
                    if headers > MAX_HEADERS {
                        return Err(too_many_headers());
                    }
                    if paths > MAX_HEADER_PATHS {
                        return Err(A::Error::custom(format_args!(
                            "more than the {MAX_HEADER_PATHS} paths with headers allowed for one site"
                        )));
                    }
                    add(&mut out, key, setting)?;
                }
                Ok(HeadersConfig(out))
            }
        }
        d.deserialize_map(V)
    }
}

/// By hand rather than `untagged`: that would buffer a tenant's whole value before trying the
/// variants, and its error wouldn't say what was expected.
impl<'de> Deserialize<'de> for HeaderSetting {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = HeaderSetting;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a header value (a string), or a table of headers for a path")
            }
            fn visit_str<E: Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(HeaderSetting::Value(v.to_string()))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut headers = BTreeMap::new();
                while let Some((name, value)) = map.next_entry::<String, String>()? {
                    add(&mut headers, name, value)?;
                    if headers.len() > MAX_HEADERS {
                        return Err(too_many_headers());
                    }
                }
                Ok(HeaderSetting::Path(headers))
            }
        }
        d.deserialize_any(V)
    }
}
