use jkbase_common::cdn::ByRegion;
use std::fmt;
use std::num::NonZeroU64;
use zeroize::Zeroizing;

/// A provider's zone. 0 is none: Bunny reads a missing or negative id as "the whole account".
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ZoneId(NonZeroU64);

impl ZoneId {
    /// `None` for 0 and for what the provider's signed 64-bit id can't hold, which would wrap to
    /// a negative one.
    pub fn new(id: u64) -> Option<Self> {
        i64::try_from(id).ok()?;
        NonZeroU64::new(id).map(Self)
    }

    pub fn get(self) -> u64 {
        self.0.get()
    }
}

impl fmt::Display for ZoneId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// How many bytes a zone may deliver in a month (P0-CDN-2). Never 0, and never more than the
/// provider's signed 64-bit field holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Cap(NonZeroU64);

impl Cap {
    /// For a zone that should deliver nothing. The block rule is what stops it; this does if the
    /// rule fails: a cap of one byte is accepted, and stopped a zone at once (measured).
    pub const LOWEST: Cap = Cap(NonZeroU64::MIN);

    /// The cap for `bytes` left to spend: with nothing left, the lowest, never "no limit".
    pub fn at_most(bytes: u64) -> Self {
        NonZeroU64::new(bytes.min(i64::MAX as u64)).map_or(Self::LOWEST, Self)
    }

    pub fn get(self) -> u64 {
        self.0.get()
    }
}

/// Text that must never be printed.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(Zeroizing<String>);

impl Secret {
    pub fn new(s: impl Into<String>) -> Self {
        Self(Zeroizing::new(s.into()))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

/// The key a zone checks signed links with: 128 random bits as 32 lowercase hex characters.
/// Bunny refuses 40 characters and more, so 256 bits don't fit.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct TokenKey(Secret);

impl TokenKey {
    pub fn new(hex: &str) -> Option<Self> {
        let ok = hex.len() == 32 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        ok.then(|| Self(Secret::new(hex)))
    }

    pub fn expose(&self) -> &str {
        self.0.expose()
    }
}

/// A certificate for one hostname, PEM.
#[derive(Clone, Debug)]
pub struct Certificate {
    pub chain_pem: String,
    pub key_pem: Secret,
}

/// Everything about a zone that jkbase decides, but its hostname and cap. A provider sets all of
/// it explicitly, its own safe values for the rest included, and [`Zone::differences`] names what
/// reads back otherwise.
#[derive(Clone, Debug)]
pub struct Wanted {
    /// The name origin answers zones on. The provider checks its certificate.
    pub origin_host: String,
    /// Sent to origin on every fetch.
    pub origin_secret: Secret,
    pub token_key: TokenKey,
    /// Refuse every request that has no valid signature: a zone of signed files.
    pub signed_only: bool,
    /// Refuse every request.
    pub blocked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZoneHost {
    pub name: String,
    pub certificate: bool,
    pub force_https: bool,
}

/// A zone as the provider describes it now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Zone {
    pub id: ZoneId,
    /// What a hostname's CNAME record must name. Public: it shows in DNS.
    pub cname: String,
    /// The provider serves it. `false` past its cap, or with the account out of funds.
    pub live: bool,
    /// Bytes a month; 0 is no limit at all.
    pub cap: u64,
    /// The provider's own count for its cap.
    pub used_this_month: u64,
    /// The provider's own hostname for the zone isn't among them.
    pub hostnames: Vec<ZoneHost>,
    /// Edge rules of any kind.
    pub rules: usize,
    /// Every request is refused by our rule.
    pub blocked: bool,
    /// It holds the token key of the [`Wanted`] it was asked with, which nobody else could have
    /// given it.
    pub has_key: bool,
    /// Names of what isn't as wanted, when asked with a [`Wanted`]. Never values.
    pub differences: Vec<String>,
}

impl Zone {
    pub fn host(&self, name: &str) -> Option<&ZoneHost> {
        self.hostnames
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(name))
    }

    /// Nothing was ever set up in it, and it can't spend without limit. Anything else may be in
    /// use by somebody, whatever our records say.
    pub fn unused(&self) -> Result<(), String> {
        if self.cap == 0 {
            return Err("it has no monthly cap".into());
        }
        if !self.hostnames.is_empty() {
            return Err("it already has a hostname".into());
        }
        if self.rules != 0 {
            return Err("it already has edge rules".into());
        }
        if self.used_this_month != 0 {
            return Err("it already has traffic this month".into());
        }
        Ok(())
    }

    /// Nobody gets anything from it: blocked, with a limit behind that, or never set up.
    pub fn serves_nobody(&self) -> bool {
        self.unused().is_ok() || (self.blocked && self.cap != 0)
    }

    /// As a zone is left when it goes out of service, or never set up.
    pub fn closed(&self) -> bool {
        let shut = self.blocked && self.cap == Cap::LOWEST.get() && self.hostnames.is_empty();
        shut || self.unused().is_ok()
    }
}

/// A UTC calendar month.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Month {
    /// `YYYY-MM`.
    pub name: String,
    /// `[start, end)`, Unix seconds.
    pub start_unix: u64,
    pub end_unix: u64,
}

/// What one zone delivered in one month so far. The figures run behind the traffic.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ZoneUsage {
    pub delivered: u64,
    /// Adds up to `delivered`.
    pub by_region: ByRegion,
}
