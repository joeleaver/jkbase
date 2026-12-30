//! The readable mail server names that lead somewhere (docs/managed-mailboxes-design.md §4.1), and
//! whether public DNS sends each here. The control API keeps the list, out of its store; the proxy
//! goes by it for certificates and on the public HTTPS port. **Not** by it alone for a login: which
//! project a name leads to is asked of the store each time.

use std::collections::HashMap;
use std::sync::{Arc, RwLock, RwLockReadGuard};

/// The labels under the platform's own domain that belong to its mail.
pub const PLATFORM_IMAP: &str = "imap";
pub const PLATFORM_SMTP: &str = "smtp";

/// What public DNS said of a name when it was last asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Points {
    /// Not since this server started.
    #[default]
    Unasked,
    Here,
    /// It has no IPv4 address.
    Nowhere,
    /// Some address of it isn't ours.
    Elsewhere,
}

/// Shared by all who hold a clone.
#[derive(Debug, Clone, Default)]
pub struct MailNames(Arc<RwLock<HashMap<String, Points>>>);

impl MailNames {
    /// The names as they are, held so: one is neither added nor taken away meanwhile.
    pub fn held(&self) -> RwLockReadGuard<'_, HashMap<String, Points>> {
        self.0.read().unwrap()
    }

    pub fn has(&self, name: &str) -> bool {
        self.held().contains_key(name)
    }

    pub fn points(&self, name: &str) -> Points {
        self.held().get(name).copied().unwrap_or_default()
    }

    /// Note where `name` leads, if it is still listed: DNS may have answered late.
    pub fn note(&self, name: &str, points: Points) {
        if let Some(p) = self.0.write().unwrap().get_mut(name) {
            *p = points;
        }
    }

    /// List `name`, keeping what is known of it.
    pub fn add(&self, name: &str) {
        let mut names = self.0.write().unwrap();
        names.entry(name.to_string()).or_default();
    }

    pub fn remove(&self, name: &str) -> bool {
        self.0.write().unwrap().remove(name).is_some()
    }
}

/// `imap.` or `smtp.<platform>`, whoever has it. `host` is normalized.
pub fn is_platform_name(host: &str, platform: &str) -> bool {
    let label = host
        .strip_suffix(platform)
        .and_then(|l| l.strip_suffix('.'));
    matches!(label, Some(PLATFORM_IMAP | PLATFORM_SMTP))
}
