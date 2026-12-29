//! Managed mailboxes: what jkbase-server and the agent of a `.mail` VM agree on. The VM runs
//! Stalwart from its own layer; `images/stalwart/settings.json` is the other half of these names,
//! and the agent's `mailbox` module checks that the two match.

use serde::{Deserialize, Serialize};

/// Where the parts of the layer are, inside the server's root. `PREFIX` is also the path below the
/// layer's mountpoint, where the agent reads the settings.
pub const PREFIX: &str = "opt/stalwart";

/// What Stalwart listens on in the VM. Only the host may reach any of them (P0-MBX-5).
pub const IMAP_PORT: u16 = 1143;
pub const SUBMISSION_PORT: u16 = 1587;
pub const LMTP_PORT: u16 = 1024;
pub const HTTP_PORT: u16 = 8080;

/// The mail VM's memory, and what its VMM needs besides.
pub const MAIL_VM_MEM_MIB: u32 = 512;
pub const MAIL_VMM_MEM_MIB: u32 = 128;
/// What one mail VM can use of the host's memory: its jail's limit, and what is reserved for it out
/// of `--mail-vm-budget-mib` for as long as it may run.
pub const MAIL_VM_SHARE_MIB: u32 = MAIL_VM_MEM_MIB + MAIL_VMM_MEM_MIB;

/// The domain of the two accounts no customer sees. `.internal` is reserved, so no customer domain
/// can be it.
pub const INTERNAL_DOMAIN: &str = "jkbase.internal";
/// The host's management account; it signs in from the host's address alone.
pub const HOST_ACCOUNT: &str = "host";
/// Where the host's probe messages go (never signs in: nobody knows its password).
pub const PROBE_ACCOUNT: &str = "probe";
/// [`PROBE_ACCOUNT`] at [`INTERNAL_DOMAIN`].
pub const PROBE_ADDRESS: &str = "probe@jkbase.internal";

/// The role every mailbox has by default, and the one of [`HOST_ACCOUNT`].
pub const MAILBOX_ROLE: &str = "jkbase mailbox";
pub const HOST_ROLE: &str = "jkbase host";

/// What an app password may do, as a list that replaces the account's own: read and send mail,
/// calendars, contacts. No JMAP (the management path), no sharing, rules, files or
/// administration. A mailbox's role has these, so it can never be widened by one.
pub const APP_PASSWORD_PERMISSIONS: &[&str] = &[
    "authenticate",
    "emailSend",
    "calendarSchedulingSend",
    "imapAuthenticate",
    "imapMyRights",
    // One's own folders only. Refusing it ends the connection, and Thunderbird asks about each.
    "imapAclGet",
    "imapAppend",
    "imapCapability",
    "imapId",
    "imapCopy",
    "imapMove",
    "imapCreate",
    "imapDelete",
    "imapEnable",
    "imapExpunge",
    "imapFetch",
    "imapIdle",
    "imapList",
    "imapLsub",
    "imapNamespace",
    "imapRename",
    "imapSearch",
    "imapSort",
    "imapSelect",
    "imapExamine",
    "imapStatus",
    "imapStore",
    "imapSubscribe",
    "imapThread",
    "imapMetadataGet",
    "imapMetadataSet",
    "davSyncCollection",
    "davExpandProperty",
    "davPrincipalList",
    "davPrincipalMatch",
    "davPrincipalSearch",
    "davPrincipalSearchPropSet",
    "davCardPropFind",
    "davCardPropPatch",
    "davCardGet",
    "davCardMkCol",
    "davCardDelete",
    "davCardPut",
    "davCardCopy",
    "davCardMove",
    "davCardLock",
    "davCardQuery",
    "davCardMultiGet",
    "davCalPropFind",
    "davCalPropPatch",
    "davCalGet",
    "davCalMkCol",
    "davCalDelete",
    "davCalPut",
    "davCalCopy",
    "davCalMove",
    "davCalLock",
    "davCalQuery",
    "davCalMultiGet",
    "davCalFreeBusyQuery",
];

/// What the password of an export may do: read letters and folders over JMAP, calendars and contacts
/// over WebDAV. Nothing in the mailbox, and no password, can be made, changed or lost
/// by it. (An upload needs no permission, so any password can store a blob for a while, within its
/// quota; it is in no folder.) `unlimitedRequests` because an
/// export asks once per letter, and at 1000 a minute a large mailbox would take hours.
///
/// A mailbox's role has these too, since a password only gets what the role has as well. Nothing
/// else can use those for JMAP: [`APP_PASSWORD_PERMISSIONS`] doesn't name them, and nobody signs in
/// without one of the two.
pub const EXPORT_PERMISSIONS: &[&str] = &[
    "authenticate",
    "unlimitedRequests",
    "jmapMailboxGet",
    "jmapMailboxQuery",
    "jmapEmailGet",
    "jmapEmailQuery",
    "davSyncCollection",
    "davCalPropFind",
    "davCalGet",
    "davCardPropFind",
    "davCardGet",
];

/// What a mailbox's role has beyond [`APP_PASSWORD_PERMISSIONS`]: arriving mail is checked against
/// the account, not against a password.
pub const RECEIVING_PERMISSIONS: &[&str] = &["emailReceive", "calendarSchedulingReceive"];

/// Host-authored facts for the mail VM, baked into its metadata image ([`Self::file`]). Holds a
/// secret: like every `_` file it is never served. No file, or one that isn't
/// [valid](Self::validate), and Stalwart isn't started.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailboxFacts {
    /// The name Stalwart greets with.
    pub hostname: String,
    /// Where the source of the running version is offered (AGPL section 13).
    pub source_url: String,
    /// The password of [`HOST_ACCOUNT`], random per VM; a new one replaces the old at next boot.
    pub admin_secret: String,
    /// Set when the disk was put back from a copy: the host's clock at that moment, in
    /// microseconds. The agent then makes every client start over, once per value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restored_at: Option<u64>,
    /// The restore isn't through: the mail server runs as [`QUEUE_HELD_ROLE`]. Its own fact, as
    /// `restored_at` stays. The host lifts it with a new image and a start. An agent from before it
    /// would read past it and send, so such facts are in a file of another name ([`Self::HELD_FILE`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hold_queue: bool,
}

/// The role in the layer's settings (`x:ClusterRole`) under which the server does all but work its
/// queue: nothing is delivered, outside or inside, nothing expires, and no writer is told anything.
pub const QUEUE_HELD_ROLE: &str = "queue-held";

/// Beside `running` in the agent's health answer: whether the mail server was started in that role.
/// Not whether it took it: one that can't read its roles at that moment logs so and sends, and has no
/// way to be asked.
pub const QUEUE_HELD_STATUS: &str = "queue_held";

/// Never the secret (P0-MBX-7).
impl std::fmt::Debug for MailboxFacts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MailboxFacts")
            .field("hostname", &self.hostname)
            .field("source_url", &self.source_url)
            .field("restored_at", &self.restored_at)
            .field("hold_queue", &self.hold_queue)
            .finish_non_exhaustive()
    }
}

/// The years 2025 to 2200, in microseconds.
const RESTORED_AT: std::ops::Range<u64> = 1_735_689_600_000_000..7_258_118_400_000_000;

/// Whether a mail VM takes `url` as its source address.
pub fn is_source_url(url: &str) -> bool {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"-._~/:".contains(&b);
    url.len() <= 200
        && url.strip_prefix("https://").is_some_and(|r| !r.is_empty())
        && url.bytes().all(plain)
}

impl MailboxFacts {
    /// Metadata-image filename. `_`-prefixed, so the agent's static server never serves it.
    pub const FILE: &'static str = "_mailbox.json";

    /// The name instead of [`Self::FILE`] while the queue is held. An agent or a server that doesn't
    /// know the hold finds no facts then, and starts no mail server.
    pub const HELD_FILE: &'static str = "_mailbox-held.json";

    /// Where they are written.
    pub fn file(&self) -> &'static str {
        match self.hold_queue {
            true => Self::HELD_FILE,
            false => Self::FILE,
        }
    }

    /// From an image, by `read` of a file there: `Ok(None)` if it has none of the two. The held one
    /// counts if both are there, and must say that it holds.
    pub fn find<E>(
        mut read: impl FnMut(&'static str) -> Result<Option<Vec<u8>>, E>,
    ) -> Result<Option<Result<Self, &'static str>>, E> {
        let held = read(Self::HELD_FILE)?;
        let must_hold = held.is_some();
        let bytes = match held {
            Some(bytes) => Some(bytes),
            None => read(Self::FILE)?,
        };
        Ok(bytes.map(|bytes| {
            // Not the parser's own message, which can quote what it read (P0-MBX-7).
            let facts: Self =
                serde_json::from_slice(&bytes).map_err(|_| "mail facts don't parse")?;
            match facts.hold_queue || !must_hold {
                true => Ok(facts),
                false => Err("mail facts of a hold don't hold"),
            }
        }))
    }

    /// The values end up inside Stalwart's settings, where some fields are expressions: a quote or
    /// a `$` in one would change what the settings say, so only plain names, URLs and secrets pass.
    pub fn validate(&self) -> Result<(), &'static str> {
        let label = |l: &str| {
            (1..=63).contains(&l.len())
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        };
        if self.hostname.len() > 253
            || !self.hostname.contains('.')
            || !self.hostname.split('.').all(label)
        {
            return Err("hostname is not a lower-case DNS name");
        }
        if !is_source_url(&self.source_url) {
            return Err("source_url is not a plain https URL");
        }
        if !(32..=128).contains(&self.admin_secret.len())
            || !self
                .admin_secret
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err("admin_secret is not 32 to 128 plain characters");
        }
        // As the program checks it. Seconds or milliseconds would stop the mail server for good.
        if self
            .restored_at
            .is_some_and(|at| !RESTORED_AT.contains(&at))
        {
            return Err("restored_at is not in microseconds since 1970");
        }
        Ok(())
    }
}

/// The agent's answer to `GET /_jkbase/wrong-passwords?since=<seq>`: who gave the mail server a wrong
/// password at its mail ports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WrongPasswords {
    /// As in [`crate::logs::LogsResponse`]: another one means that `seq` began anew.
    pub boot_id: String,
    pub rows: Vec<WrongPassword>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WrongPassword {
    pub seq: u64,
    /// The client's end of its connection to the host, as the host told the mail server.
    pub client: std::net::SocketAddr,
}

impl WrongPasswords {
    /// The agent keeps no more, and the host takes no more at a time.
    pub const MAX_ROWS: usize = 512;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts() -> MailboxFacts {
        MailboxFacts {
            hostname: "mail.example.com".into(),
            source_url: "https://example.com/source/abc123".into(),
            admin_secret: "s3cret-s3cret-s3cret-s3cret-s3cret".into(),
            restored_at: None,
            hold_queue: false,
        }
    }

    #[test]
    fn values_that_could_change_the_settings_are_refused() {
        assert_eq!(facts().validate(), Ok(()));
        for bad in [
            "",
            "mail",
            "mail.example.com'",
            "a..b",
            "-a.example.com",
            "Mail.example.com",
            "${data}.example.com",
        ] {
            let mut f = facts();
            f.hostname = bad.into();
            assert!(f.validate().is_err(), "hostname {bad:?}");
        }
        for bad in [
            "",
            "https://",
            "http://example.com/",
            "https://example.com/'+x",
            "https://example.com/${data}",
            "https://example.com/a\r\nX: y",
            "https://example.com/a b",
        ] {
            let mut f = facts();
            f.source_url = bad.into();
            assert!(f.validate().is_err(), "source_url {bad:?}");
        }
        for bad in ["", "short", "s3cret-s3cret-s3cret-s3cret-s3cr:t"] {
            let mut f = facts();
            f.admin_secret = bad.into();
            assert!(f.validate().is_err(), "admin_secret {bad:?}");
        }
        for (at, ok) in [
            (1_798_000_000, false),
            (1_798_000_000_000, false),
            (1_798_000_000_000_000, true),
            (1_798_000_000_000_000_000, false),
        ] {
            let mut f = facts();
            f.restored_at = Some(at);
            assert_eq!(f.validate().is_ok(), ok, "restored_at {at}");
        }
    }

    #[test]
    fn the_secret_is_not_printed() {
        assert!(!format!("{:?}", facts()).contains("s3cret"));
    }

    /// An image from before this fact says the same as one without a hold, so no VM restarts for it.
    #[test]
    fn a_hold_is_said_only_while_it_lasts() {
        let mut f = facts();
        let json = serde_json::to_value(&f).unwrap();
        assert!(json.get("hold_queue").is_none());
        assert_eq!(serde_json::from_value::<MailboxFacts>(json).unwrap(), f);
        f.hold_queue = true;
        let json = serde_json::to_value(&f).unwrap();
        assert_eq!(serde_json::from_value::<MailboxFacts>(json).unwrap(), f);
    }

    /// The first to look for is the held one, and it must hold.
    #[test]
    fn facts_of_a_hold_are_in_a_file_of_their_own() {
        let mut f = facts();
        assert_eq!(f.file(), "_mailbox.json");
        let free = serde_json::to_vec(&f).unwrap();
        f.hold_queue = true;
        assert_eq!(f.file(), "_mailbox-held.json");
        let held = serde_json::to_vec(&f).unwrap();
        let find = |in_held: Option<&Vec<u8>>, in_free: Option<&Vec<u8>>| {
            let found = MailboxFacts::find(|name| {
                let of_hold = name == MailboxFacts::HELD_FILE;
                Ok::<_, ()>(if of_hold { in_held } else { in_free }.cloned())
            });
            found.unwrap().map(|f| f.map(|f| f.hold_queue))
        };
        assert_eq!(find(None, None), None);
        assert_eq!(find(None, Some(&free)), Some(Ok(false)));
        assert_eq!(find(Some(&held), Some(&free)), Some(Ok(true)));
        assert!(find(Some(&free), Some(&free)).unwrap().is_err());
        assert!(MailboxFacts::find(|_| Err(())).is_err());
    }

    /// A fact missing from the file must fail the parse, not become an empty password.
    #[test]
    fn missing_facts_do_not_default() {
        let json = serde_json::to_value(facts()).unwrap();
        assert!(serde_json::from_value::<MailboxFacts>(json.clone()).is_ok());
        for key in ["hostname", "source_url", "admin_secret"] {
            let mut j = json.clone();
            j.as_object_mut().unwrap().remove(key);
            assert!(serde_json::from_value::<MailboxFacts>(j).is_err(), "{key}");
        }
    }
}
