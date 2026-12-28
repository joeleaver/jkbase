//! Everything the host can ask, and nothing else: no caller names a method, a filter or an object
//! (§8.2). What comes back is parsed into the types here.

use crate::client::{Client, Dial, Error, HOST_ADDRESS, broken, taken};
use chrono::{DateTime, SecondsFormat, Utc};
use jkbase_common::mailbox::{
    APP_PASSWORD_PERMISSIONS, EXPORT_PERMISSIONS, INTERNAL_DOMAIN, PROBE_ACCOUNT,
};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// More objects of a kind than any plane has (at most 200 mailboxes): the VM isn't what we made.
const MAX_OBJECTS: usize = 1000;
/// All answers about the objects of a kind together, three times what the largest plane comes to:
/// they are held for a whole run, which a VM can draw out.
pub(crate) const MAX_LISTED: usize = 4 << 20;
/// Asked for at once. An account with all its aliases is about 6 KiB, an answer at most 1 MiB; and
/// beyond 500 Stalwart leaves objects out without a word.
const BATCH: usize = 50;
/// Queue entries looked at in one round. A longer queue counts for less than it holds.
const MAX_QUEUED: usize = 1000;

pub(crate) enum Op<'a> {
    Ids(Kind, usize),
    Get(Kind, &'a [String]),
    AddDomain(&'a str),
    /// Its keys, DNS and certificate are nobody's job in the VM; no catch-all, no second name.
    PlainDomain(&'a str),
    RemoveDomain(&'a str),
    AddAccount(&'a Fields),
    SetAccount(&'a str, &'a Fields),
    /// The ids of waiting letters with somebody due at the first time or later, and at the second or
    /// earlier: from this position on, so many at most, the first due first.
    Waiting(&'a str, Option<&'a str>, usize, usize),
    /// Changes to waiting letters by path, by id: recipients taken out or put off. Only
    /// [`crate::queue`] may, after a restore.
    ChangeWaiting(Map<String, Value>),
    /// Its mail with it: only `Run::destroy` may, by the rule in [`crate::mark`], and
    /// [`crate::remake_probe`], for the one account that is nobody's.
    RemoveAccount(&'a str),
    /// The app passwords of an account, by id and description: never the secret.
    Passwords(&'a str),
    /// For an account, with this tag. The answer holds the secret, once.
    AddPassword(&'a str, &'a str),
    /// The same for an export, until then.
    AddExportPassword(&'a str, &'a str, DateTime<Utc>),
    RemovePassword(&'a str, &'a str),
    /// The ids of the domain the host's own accounts are in.
    InternalDomain,
    /// The ids of the accounts named as the probe's is, in this domain.
    ProbeAccounts(&'a str),
    /// The ids of up to so many letters, whichever folder they are in. **For the probe's account
    /// only**, as are the next two.
    ProbeLetters(&'a str, usize),
    /// The `Message-ID`s of these letters.
    ProbeLetterNames(&'a str, &'a [String]),
    RemoveProbeLetters(&'a str, &'a [String]),
    /// The next ids of an account's folders. **This and the next three are an export's,** which signs
    /// in as the mailbox: customers' mail is never the host's to list.
    FolderIds(&'a str, usize),
    Folders(&'a str, &'a [String]),
    /// The ids of up to so many letters in the order they arrived, after this one. By position, one
    /// that goes meanwhile would make the next be left out.
    LetterIds(&'a str, usize, Option<&'a str>),
    Letters(&'a str, &'a [String]),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Domain,
    Account,
    Queued,
    /// The same letters, for [`crate::queue`]: whose they are, who they are for and when.
    Waiting,
}

/// The fields of an account the host sets; `None` leaves one as it is.
#[derive(Debug, Default)]
pub(crate) struct Fields {
    /// Local part and the domain's id.
    pub name: Option<(String, String)>,
    pub description: Option<String>,
    pub aliases: Option<BTreeSet<(String, String)>>,
    pub permissions: Option<Permissions>,
    pub quota: Option<u64>,
    /// The role every mailbox has, and no group.
    pub plain_role: bool,
}

impl Fields {
    pub fn is_empty(&self) -> bool {
        self.wire().as_object().is_some_and(Map::is_empty)
    }

    fn wire(&self) -> Value {
        let mut out = Map::new();
        if let Some((name, domain)) = &self.name {
            out.insert("name".into(), name.as_str().into());
            out.insert("domainId".into(), domain.as_str().into());
        }
        if let Some(d) = &self.description {
            out.insert("description".into(), d.as_str().into());
        }
        if let Some(aliases) = &self.aliases {
            let list = aliases.iter().enumerate().map(|(i, (name, domain))| {
                let alias = json!({"name": name, "domainId": domain, "enable": true});
                (i.to_string(), alias)
            });
            out.insert("aliases".into(), Value::Object(list.collect()));
        }
        if let Some(p) = &self.permissions {
            out.insert("permissions".into(), p.wire());
        }
        if let Some(q) = self.quota {
            out.insert("quotas".into(), json!({ "maxDiskQuota": q }));
        }
        if self.plain_role {
            out.insert("roles".into(), json!({"@type": "User"}));
            out.insert("memberGroupIds".into(), json!({}));
        }
        Value::Object(out)
    }
}

/// An account's own, over those of its role.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct Permissions {
    #[serde(rename = "@type")]
    pub kind: String,
    #[serde(default, rename = "enabledPermissions")]
    pub enabled: BTreeMap<String, bool>,
    #[serde(default, rename = "disabledPermissions")]
    pub disabled: BTreeMap<String, bool>,
}

impl Permissions {
    /// All of the role's but `without`.
    pub fn without(without: &[&str]) -> Self {
        Self {
            kind: if without.is_empty() {
                "Inherit"
            } else {
                "Merge"
            }
            .into(),
            enabled: BTreeMap::new(),
            disabled: without.iter().map(|p| (p.to_string(), true)).collect(),
        }
    }

    fn wire(&self) -> Value {
        match self.kind.as_str() {
            "Inherit" => json!({"@type": "Inherit"}),
            kind => json!({
                "@type": kind,
                "enabledPermissions": self.enabled,
                "disabledPermissions": self.disabled,
            }),
        }
    }
}

/// Whether an object has any fields: which isn't kept.
fn any<'de, D: serde::Deserializer<'de>>(object: D) -> Result<bool, D::Error> {
    Ok(!Map::deserialize(object)?.is_empty())
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Typed {
    #[serde(rename = "@type")]
    pub kind: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Domain {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub enable: bool,
    #[serde(default, rename = "aliases", deserialize_with = "any")]
    pub has_aliases: bool,
    #[serde(default)]
    pub catch_all_address: Option<String>,
    #[serde(default)]
    pub allow_relaying: bool,
    pub dkim_management: Typed,
    pub dns_management: Typed,
    pub certificate_management: Typed,
}

impl Domain {
    /// As [`Op::AddDomain`] makes it.
    pub fn new(id: String, name: String) -> Self {
        let manual = || Typed {
            kind: "Manual".into(),
        };
        Self {
            id,
            name,
            enable: true,
            has_aliases: false,
            catch_all_address: None,
            allow_relaying: false,
            dkim_management: manual(),
            dns_management: manual(),
            certificate_management: manual(),
        }
    }

    pub fn is_plain(&self) -> bool {
        self.enable
            && !self.has_aliases
            && self.catch_all_address.is_none()
            && !self.allow_relaying
            && [
                &self.dkim_management,
                &self.dns_management,
                &self.certificate_management,
            ]
            .iter()
            .all(|m| m.kind == "Manual")
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Alias {
    pub name: String,
    pub domain_id: String,
    #[serde(default)]
    pub enable: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Account {
    pub id: String,
    #[serde(rename = "@type")]
    pub kind: String,
    pub name: String,
    pub domain_id: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub aliases: BTreeMap<String, Alias>,
    #[serde(default)]
    pub permissions: Option<Permissions>,
    #[serde(default)]
    pub roles: Option<Typed>,
    #[serde(default, rename = "memberGroupIds", deserialize_with = "any")]
    pub in_groups: bool,
    #[serde(default)]
    pub quotas: BTreeMap<String, u64>,
    #[serde(default)]
    pub used_disk_quota: u64,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Queued {
    #[allow(dead_code)] // `Object` needs it.
    pub id: String,
    #[serde(default)]
    pub size: u64,
    /// By address; what of each isn't asked.
    #[serde(default)]
    pub recipients: BTreeMap<String, serde::de::IgnoredAny>,
}

/// An app password, without its secret. Its id is given out again once it is gone, so the host
/// knows it by the tag in its description.
#[derive(Debug, Deserialize)]
pub(crate) struct Password {
    pub id: String,
    #[serde(default)]
    pub description: String,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Domain => "x:Domain",
            Self::Account => "x:Account",
            Self::Queued | Self::Waiting => "x:QueuedMessage",
        }
    }

    /// Never credentials, nor anything of a letter but its size and envelope.
    fn properties(self) -> &'static [&'static str] {
        match self {
            Self::Domain => &[
                "id",
                "name",
                "enable",
                "aliases",
                "catchAllAddress",
                "allowRelaying",
                "dkimManagement",
                "dnsManagement",
                "certificateManagement",
            ],
            Self::Account => &[
                "id",
                "@type",
                "name",
                "domainId",
                "description",
                "aliases",
                "permissions",
                "roles",
                "memberGroupIds",
                "quotas",
                "usedDiskQuota",
            ],
            Self::Queued => &["id", "size", "recipients"],
            Self::Waiting => &["id", "returnPath", "createdAt", "recipients"],
        }
    }
}

impl Op<'_> {
    pub fn wire(&self) -> (&'static str, Value) {
        const DOMAIN: &str = "x:Domain/set";
        const ACCOUNT: &str = "x:Account/set";
        const PASSWORD: &str = "x:AppPassword/set";
        let manual = || json!({"@type": "Manual"});
        let may = |list: &[&str]| -> Map<String, Value> {
            list.iter().map(|p| (p.to_string(), true.into())).collect()
        };
        match self {
            Op::Ids(kind, from) => {
                let method = match kind {
                    Kind::Domain => "x:Domain/query",
                    Kind::Account => "x:Account/query",
                    Kind::Queued | Kind::Waiting => "x:QueuedMessage/query",
                };
                (method, json!({ "position": from }))
            }
            Op::Get(kind, ids) => {
                let method = match kind {
                    Kind::Domain => "x:Domain/get",
                    Kind::Account => "x:Account/get",
                    Kind::Queued | Kind::Waiting => "x:QueuedMessage/get",
                };
                (method, json!({"ids": ids, "properties": kind.properties()}))
            }
            Op::AddDomain(name) => {
                let new = json!({
                    "name": name,
                    "dkimManagement": manual(),
                    "dnsManagement": manual(),
                    "certificateManagement": manual(),
                });
                (DOMAIN, json!({"create": {"new": new}}))
            }
            Op::PlainDomain(id) => {
                let plain = json!({
                    "enable": true,
                    "aliases": {},
                    "catchAllAddress": null,
                    "allowRelaying": false,
                    "dkimManagement": manual(),
                    "dnsManagement": manual(),
                    "certificateManagement": manual(),
                });
                (DOMAIN, json!({"update": {*id: plain}}))
            }
            Op::RemoveDomain(id) => (DOMAIN, json!({"destroy": [id]})),
            Op::AddAccount(fields) => {
                let mut new = fields.wire();
                new["@type"] = "User".into();
                // No password of its own, so none that could be guessed: people have app passwords.
                new["credentials"] = json!({});
                (ACCOUNT, json!({"create": {"new": new}}))
            }
            Op::SetAccount(id, fields) => (ACCOUNT, json!({"update": {*id: fields.wire()}})),
            Op::Waiting(from, to, at, most) => {
                let sort = json!([{"property": "due", "isAscending": true}]);
                let mut due = json!({"dueIsGreaterThanOrEqual": from});
                if let Some(to) = to {
                    due["dueIsLessThanOrEqual"] = (*to).into();
                }
                let page = json!({"position": at, "limit": most, "sort": sort, "filter": due});
                ("x:QueuedMessage/query", page)
            }
            Op::ChangeWaiting(changes) => ("x:QueuedMessage/set", json!({ "update": changes })),
            Op::RemoveAccount(id) => (ACCOUNT, json!({"destroy": [id]})),
            Op::Passwords(account) => {
                let what = ["id", "description"];
                let all = json!({"accountId": account, "ids": null, "properties": what});
                ("x:AppPassword/get", all)
            }
            Op::AddPassword(account, tag) => {
                // Replacing: with the role's own it could make another and outlive itself (§4.4).
                let new = json!({
                    "description": tag,
                    "permissions": {"@type": "Replace", "permissions": may(APP_PASSWORD_PERMISSIONS)},
                });
                (
                    PASSWORD,
                    json!({"accountId": account, "create": {"new": new}}),
                )
            }
            Op::AddExportPassword(account, tag, until) => {
                let new = json!({
                    "description": tag,
                    "permissions": {"@type": "Replace", "permissions": may(EXPORT_PERMISSIONS)},
                    "expiresAt": until.to_rfc3339_opts(SecondsFormat::Secs, true),
                    "allowedIps": {HOST_ADDRESS.to_string(): true},
                });
                (
                    PASSWORD,
                    json!({"accountId": account, "create": {"new": new}}),
                )
            }
            Op::RemovePassword(account, id) => {
                (PASSWORD, json!({"accountId": account, "destroy": [id]}))
            }
            Op::InternalDomain => {
                let named = json!({"name": INTERNAL_DOMAIN});
                ("x:Domain/query", json!({"filter": named, "position": 0}))
            }
            Op::ProbeAccounts(domain) => {
                let named = json!({"name": PROBE_ACCOUNT, "domainId": domain});
                ("x:Account/query", json!({"filter": named, "position": 0}))
            }
            Op::ProbeLetters(account, most) => {
                let some = json!({"accountId": account, "position": 0, "limit": most});
                ("Email/query", some)
            }
            Op::ProbeLetterNames(account, ids) => {
                let names = json!({"accountId": account, "ids": ids, "properties": ["messageId"]});
                ("Email/get", names)
            }
            Op::RemoveProbeLetters(account, ids) => {
                ("Email/set", json!({"accountId": account, "destroy": ids}))
            }
            Op::FolderIds(account, from) => (
                "Mailbox/query",
                json!({"accountId": account, "position": from}),
            ),
            Op::Folders(account, ids) => {
                let what = ["id", "name", "parentId", "role"];
                let these = json!({"accountId": account, "ids": ids, "properties": what});
                ("Mailbox/get", these)
            }
            Op::LetterIds(account, most, after) => {
                let sort = json!([{"property": "receivedAt", "isAscending": true}]);
                let mut page = json!({"accountId": account, "sort": sort, "limit": most});
                if let Some(after) = after {
                    page["anchor"] = (*after).into();
                    page["anchorOffset"] = 1.into();
                }
                ("Email/query", page)
            }
            Op::Letters(account, ids) => {
                let what = [
                    "id",
                    "blobId",
                    "size",
                    "mailboxIds",
                    "keywords",
                    "receivedAt",
                ];
                let these = json!({"accountId": account, "ids": ids, "properties": what});
                ("Email/get", these)
            }
        }
    }
}

/// An id the VM gave, before it goes into a request or a row.
pub(crate) fn sound(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_graphic())
}

impl<D: Dial> Client<D> {
    async fn ids(&self, kind: Kind) -> Result<Vec<String>, Error> {
        let (mut ids, mut seen) = (Vec::new(), BTreeSet::new());
        loop {
            let answer = self.call(Op::Ids(kind, ids.len())).await?;
            let page = answer["ids"].as_array().ok_or_else(|| broken("no ids"))?;
            let before = ids.len();
            for id in page {
                let id = id.as_str().filter(|id| sound(id));
                let id = id.ok_or_else(|| broken("an id that is none"))?;
                if seen.insert(id.to_string()) {
                    ids.push(id.to_string());
                }
            }
            if ids.len() == before {
                return Ok(ids);
            }
            if kind == Kind::Queued && ids.len() >= MAX_QUEUED {
                ids.truncate(MAX_QUEUED);
                return Ok(ids);
            }
            if ids.len() > MAX_OBJECTS {
                return Err(broken(format_args!("too many of {}", kind.name())));
            }
        }
    }

    pub(crate) async fn get<T: DeserializeOwned>(
        &self,
        kind: Kind,
        ids: &[String],
    ) -> Result<Vec<T>, Error> {
        let (mut out, mut listed) = (Vec::new(), 0);
        for ids in ids.chunks(BATCH) {
            let (mut answer, size) = self.sized(Op::Get(kind, ids)).await?;
            listed += size;
            if listed > MAX_LISTED {
                match kind {
                    Kind::Queued => break,
                    _ => return Err(broken(format_args!("too much of {}", kind.name()))),
                }
            }
            let Value::Array(list) = taken(&mut answer, "/list") else {
                return Err(broken("no list"));
            };
            // Each of them once at most.
            let mut ids: BTreeSet<&str> = ids.iter().map(String::as_str).collect();
            for object in list {
                // The error could quote what it didn't like.
                let asked = object["id"].as_str().is_some_and(|id| ids.remove(id));
                if !asked {
                    return Err(broken(format_args!("{} not asked for", kind.name())));
                }
                let object = serde_json::from_value(object)
                    .map_err(|_| broken(format_args!("{} not as expected", kind.name())))?;
                out.push(object);
            }
        }
        Ok(out)
    }

    pub(crate) async fn domains(&self) -> Result<Vec<Domain>, Error> {
        self.get(Kind::Domain, &self.ids(Kind::Domain).await?).await
    }

    pub(crate) async fn accounts(&self) -> Result<Vec<Account>, Error> {
        self.get(Kind::Account, &self.ids(Kind::Account).await?)
            .await
    }

    /// The account as it is now; `None` if it isn't there.
    pub(crate) async fn account(&self, id: &str) -> Result<Option<Account>, Error> {
        Ok(self.get(Kind::Account, &[id.to_string()]).await?.pop())
    }

    pub(crate) async fn queued(&self) -> Result<Vec<Queued>, Error> {
        self.get(Kind::Queued, &self.ids(Kind::Queued).await?).await
    }

    /// The id of what `op` created.
    pub(crate) async fn create(&self, op: Op<'_>) -> Result<String, Error> {
        let answer = self.call(op).await?;
        let id = answer["created"]["new"]["id"].as_str();
        let id = id.filter(|id| sound(id));
        Ok(id.ok_or_else(|| broken("created without an id"))?.into())
    }

    /// `op` updates or destroys the object `id`.
    pub(crate) async fn change(&self, op: Op<'_>, id: &str) -> Result<(), Error> {
        let answer = self.call(op).await?;
        let updated = answer["updated"].as_object();
        let destroyed = answer["destroyed"].as_array();
        let done = updated.is_some_and(|m| m.contains_key(id))
            || destroyed.is_some_and(|l| l.iter().any(|i| i == id));
        done.then_some(())
            .ok_or_else(|| broken("not said to be done"))
    }
}
