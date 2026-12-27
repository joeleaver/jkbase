//! `[hosting.headers]` / `[sites.<name>.headers]`: response headers as written, in
//! `jkbase.toml` and in the `_sites.json` it becomes. Only the shape lives here; which names,
//! values and paths are allowed, and which rule wins, is `jkbase_routing::headers`, applied at
//! deploy and again by whoever serves the site.

use serde::de::{Error, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeMap;
use std::fmt;

/// `"Header-Name" = "value"` for the whole site, `"/path" = { "Header-Name" = "value" }` for part
/// of it. A header name can't contain `/`, so a key is never both.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct HeadersConfig(pub BTreeMap<String, HeaderSetting>);

impl HeadersConfig {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum HeaderSetting {
    Value(String),
    Path(BTreeMap<String, String>),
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
                while let Some((name, value)) = map.next_entry()? {
                    headers.insert(name, value);
                }
                Ok(HeaderSetting::Path(headers))
            }
        }
        d.deserialize_any(V)
    }
}
