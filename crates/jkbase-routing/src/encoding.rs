//! Which files have compressed copies, and which copy a client takes (`Accept-Encoding`). No I/O:
//! the proxy asks both when it serves a file, and the first when it makes the copies.

use std::path::Path;

/// A compressed copy's encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Encoding {
    Brotli,
    Gzip,
}

impl Encoding {
    pub const ALL: [Encoding; 2] = [Self::Brotli, Self::Gzip];

    /// As `Content-Encoding` names it.
    pub fn token(self) -> &'static str {
        match self {
            Self::Brotli => "br",
            Self::Gzip => "gzip",
        }
    }

    /// What a copy's file name and `ETag` end in.
    pub fn suffix(self) -> &'static str {
        match self {
            Self::Brotli => "br",
            Self::Gzip => "gz",
        }
    }
}

/// Whether files named so are worth compressing: text, and formats that aren't compressed already.
pub fn compressible(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "html"
            | "htm"
            | "shtml"
            | "shtm"
            | "css"
            | "js"
            | "mjs"
            | "json"
            | "map"
            | "webmanifest"
            | "svg"
            | "xml"
            | "txt"
            | "md"
            | "csv"
            | "wasm"
            | "ttf"
            | "otf"
            | "ico"
            | "bmp"
    )
}

/// What a client accepts, from its `Accept-Encoding` headers: each weight in thousandths, 0 for
/// "no". The default is a client that sent none: the plain file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AcceptEncoding {
    brotli: u16,
    gzip: u16,
    /// 0 also when it isn't named: a copy that is accepted at all then wins.
    identity: u16,
}

impl AcceptEncoding {
    /// From the values of every `Accept-Encoding` line. An entry with a malformed weight counts as
    /// refused: the plain file is always right.
    pub fn parse<'a>(values: impl IntoIterator<Item = &'a str>) -> Self {
        let (mut brotli, mut gzip, mut identity, mut rest) = (None, None, None, None);
        for entry in values.into_iter().flat_map(|v| v.split(',')) {
            let mut parts = entry.split(';').map(str::trim);
            let name = parts.next().unwrap_or_default().to_ascii_lowercase();
            let slot = match name.as_str() {
                "br" => &mut brotli,
                "gzip" | "x-gzip" => &mut gzip,
                "identity" => &mut identity,
                "*" => &mut rest,
                _ => continue,
            };
            *slot = Some(weight(parts));
        }
        let of = |named: Option<u16>| named.or(rest).unwrap_or(0);
        Self {
            brotli: of(brotli),
            gzip: of(gzip),
            identity: of(identity),
        }
    }

    /// The copy to send of those there are, given with their sizes; `None` for the plain file. The
    /// client's favourite, and the smallest of several it likes the same.
    pub fn choose(
        self,
        copies: impl IntoIterator<Item = (Encoding, u64)>,
    ) -> Option<(Encoding, u64)> {
        let weight = |e| match e {
            Encoding::Brotli => self.brotli,
            Encoding::Gzip => self.gzip,
        };
        (copies.into_iter())
            .filter(|&(e, _)| weight(e) > 0 && weight(e) >= self.identity)
            .max_by_key(|&(e, size)| (weight(e), std::cmp::Reverse(size)))
    }
}

/// An entry's `q`, in thousandths: 1 when it has none, 0 when it is malformed.
fn weight<'a>(params: impl Iterator<Item = &'a str>) -> u16 {
    for param in params {
        let Some((name, value)) = param.split_once('=') else {
            continue;
        };
        if !name.trim().eq_ignore_ascii_case("q") {
            continue;
        }
        return match value.trim().parse::<f32>() {
            Ok(q) if (0.0..=1.0).contains(&q) => (q * 1000.0).round() as u16,
            _ => 0,
        };
    }
    1000
}

#[cfg(test)]
mod tests {
    use super::*;
    use Encoding::{Brotli, Gzip};

    #[test]
    fn a_client_gets_what_it_asks_for() {
        let both = [(Brotli, 9), (Gzip, 14)];
        let cases: &[(&[&str], Option<Encoding>)] = &[
            (&[], None),
            (&[""], None),
            (&["gzip, deflate, br, zstd"], Some(Brotli)),
            (&["gzip", "br"], Some(Brotli)),
            (&["GZIP"], Some(Gzip)),
            (&["x-gzip"], Some(Gzip)),
            (&["br;q=0.5, gzip"], Some(Gzip)),
            (&["br;q=0, gzip;q=0.001"], Some(Gzip)),
            (&["br ; Q=0 , gzip ; q=0.0"], None),
            (&["br;q=0.000"], None),
            (&["identity"], None),
            (&["gzip;q=0.5, identity"], None),
            (&["gzip;q=0.5, identity;q=0.5"], Some(Gzip)),
            (&["identity;q=0, br"], Some(Brotli)),
            (&["*"], Some(Brotli)),
            (&["*;q=0"], None),
            (&["br;q=0, *"], Some(Gzip)),
            (&["deflate, zstd"], None),
            // Malformed weights: refused.
            (&["br;q=nan, gzip;q=2"], None),
            (&["br;q=-1, gzip;q="], None),
            (&["brotli, gz"], None),
        ];
        for (sent, want) in cases {
            let accept = AcceptEncoding::parse(sent.iter().copied());
            assert_eq!(accept.choose(both).map(|c| c.0), *want, "{sent:?}");
        }
        let accept = AcceptEncoding::parse(["br, gzip"]);
        assert_eq!(accept.choose([(Brotli, 9), (Gzip, 8)]), Some((Gzip, 8)));
        assert_eq!(accept.choose([]), None);
        // Its favourite isn't there, and it likes the plain file better than the other.
        let accept = AcceptEncoding::parse(["br, identity;q=0.9, gzip;q=0.5"]);
        assert_eq!(accept.choose([(Gzip, 8)]), None);
    }
}
