//! A mail server as far as the host's calls go: its rules on addresses and domains, and
//! the letters a test puts in. For tests, those of the server too.

use crate::client::Dial;
use anyhow::{Result, bail};
use jkbase_common::mailbox::{HOST_ACCOUNT, INTERNAL_DOMAIN, PROBE_ACCOUNT};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

pub mod queue;

pub const SECRET: &str = "the-hosts-secret-0123456789";

/// One request as it came: the PROXY header, the head, the body.
pub async fn request(stream: &mut DuplexStream) -> Result<(Vec<u8>, String, Value)> {
    let mut proxy = vec![0; 28];
    stream.read_exact(&mut proxy).await?;
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await?);
    }
    let head = String::from_utf8(head)?.to_ascii_lowercase();
    let length = head.split("content-length: ").nth(1).unwrap();
    let mut body = vec![0; length.lines().next().unwrap().parse()?];
    stream.read_exact(&mut body).await?;
    Ok((proxy, head, serde_json::from_slice(&body)?))
}

pub fn response(body: &str) -> String {
    let length = body.len();
    format!("HTTP/1.1 200 OK\r\ncontent-length: {length}\r\n\r\n{body}")
}

/// How a call ends that the host doesn't get through.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Cut {
    /// It never got there.
    Unsent,
    /// It was done, and the answer is lost.
    Unheard,
}

#[derive(Clone)]
pub struct State {
    pub domains: BTreeMap<String, Value>,
    pub accounts: BTreeMap<String, Value>,
    /// Letters in its queue, as `/get` tells them.
    pub queued: Vec<Value>,
    /// Addresses a letter was sent to by [`State::turn`], and writers told of a failure.
    pub sent: Vec<String>,
    /// With each page of the queue it tells, the first letter nobody is parked in goes.
    pub busy: bool,
    /// So many ids of its queue at once, whatever it is asked for.
    pub page: usize,
    pub notices: Vec<String>,
    /// By account, then by number: what one app password's `/get` tells, and its secret.
    pub passwords: BTreeMap<String, BTreeMap<u32, Value>>,
    /// The letters of each account, by id; [`State::letter`] puts one in.
    pub letters: BTreeMap<String, BTreeMap<String, String>>,
    made: u32,
    /// Every change that was asked for, in order.
    pub asked: Vec<(String, Value)>,
    /// It says no to whatever is about this: a word in what is made or changed, or a call by name
    /// (`Email/query`, `Email/get`, `Email/set`).
    pub refuses: Option<&'static str>,
    /// It says it destroyed an account or a letter, and didn't.
    pub lies: bool,
}

pub struct Vm {
    pub state: Mutex<State>,
    pub calls: AtomicUsize,
    pub cut: Mutex<Option<(usize, Cut)>>,
}

fn no(kind: &str) -> Value {
    json!({"type": kind, "description": format!("no, {SECRET}")})
}

/// Name and domain of an account and of each of its aliases.
fn places(account: &Value) -> Vec<(String, String)> {
    let place = |o: &Value| {
        let part = |k: &str| o[k].as_str().unwrap().to_string();
        (part("name"), part("domainId"))
    };
    let aliases = account["aliases"].as_object().unwrap().values();
    aliases.chain([account]).map(place).collect()
}

fn put(object: &mut Value, fields: &Value) {
    for (k, v) in fields.as_object().unwrap() {
        object[k] = v.clone();
    }
}

impl State {
    fn new() -> Self {
        let mut state = Self {
            domains: BTreeMap::new(),
            accounts: BTreeMap::new(),
            queued: Vec::new(),
            sent: Vec::new(),
            busy: false,
            page: 5000,
            notices: Vec::new(),
            passwords: BTreeMap::new(),
            letters: BTreeMap::new(),
            made: 0,
            asked: Vec::new(),
            refuses: None,
            lies: false,
        };
        let domain = state.add_domain(json!({"name": INTERNAL_DOMAIN})).unwrap();
        for name in [HOST_ACCOUNT, PROBE_ACCOUNT] {
            let new = json!({"@type": "User", "name": name, "domainId": domain,
                "roles": {"@type": "Custom", "roleIds": {"b": true}}});
            state.add_account(new).unwrap();
        }
        state.asked.clear();
        state
    }

    fn id(&mut self) -> String {
        self.made += 1;
        format!("i{:04}", self.made)
    }

    pub fn add_domain(&mut self, fields: Value) -> Result<String, Value> {
        if self.domains.values().any(|d| d["name"] == fields["name"]) {
            return Err(no("primaryKeyViolation"));
        }
        let auto = json!({"@type": "Automatic"});
        let mut new = json!({"enable": true, "aliases": {}, "catchAllAddress": null,
            "allowRelaying": false, "dkimManagement": auto, "dnsManagement": auto,
            "certificateManagement": auto});
        put(&mut new, &fields);
        let id = self.id();
        new["id"] = id.as_str().into();
        self.domains.insert(id.clone(), new);
        Ok(id)
    }

    fn check(&self, id: &str, account: &Value) -> Result<(), Value> {
        let own = places(account);
        let others = self.accounts.iter().filter(|(other, _)| *other != id);
        let taken: BTreeSet<_> = others.flat_map(|(_, a)| places(a)).collect();
        if own.iter().any(|p| taken.contains(p)) {
            return Err(no("primaryKeyViolation"));
        }
        if own.iter().any(|(_, d)| !self.domains.contains_key(d)) {
            return Err(no("invalidProperties"));
        }
        Ok(())
    }

    pub fn add_account(&mut self, fields: Value) -> Result<String, Value> {
        let mut new = json!({"description": null, "aliases": {}, "memberGroupIds": {},
            "permissions": {"@type": "Inherit"}, "roles": {"@type": "User"}, "quotas": {},
            "usedDiskQuota": 0});
        put(&mut new, &fields);
        let id = self.id();
        new["id"] = id.as_str().into();
        self.check(&id, &new)?;
        self.accounts.insert(id.clone(), new);
        Ok(id)
    }

    fn update(&mut self, method: &str, id: &str, fields: &Value) -> Result<(), Value> {
        if method == "x:Domain/set" {
            let domain = self.domains.get_mut(id).ok_or(no("notFound"))?;
            put(domain, fields);
            return Ok(());
        }
        let mut account = self.accounts.get(id).cloned().ok_or(no("notFound"))?;
        put(&mut account, fields);
        self.check(id, &account)?;
        self.accounts.insert(id.into(), account);
        Ok(())
    }

    fn destroy(&mut self, method: &str, id: &str) -> Result<(), Value> {
        if method == "x:Account/set" {
            let found = self.accounts.contains_key(id);
            if !self.lies {
                self.accounts.remove(id);
                self.passwords.remove(id);
                self.letters.remove(id);
            }
            return found.then_some(()).ok_or(no("notFound"));
        }
        let mut used = self.accounts.values().flat_map(places);
        if used.any(|(_, domain)| domain == id) {
            return Err(no("objectIsLinked"));
        }
        self.domains.remove(id).map(drop).ok_or(no("notFound"))
    }

    /// The account with this address, an alias's too.
    pub fn account_at(&self, address: &str) -> Option<String> {
        let at = |(name, domain): (String, String)| {
            let domain = self.domains[&domain]["name"].as_str().unwrap();
            format!("{name}@{domain}") == address
        };
        let mut all = self.accounts.iter();
        let found = all.find(|(_, a)| places(a).into_iter().any(at));
        found.map(|(id, _)| id.clone())
    }

    /// What LMTP does with a letter for `address`: its id, or `None` if nobody has that.
    pub fn letter(&mut self, address: &str, text: &str) -> Option<String> {
        let account = self.account_at(address)?;
        let id = self.id();
        let own = self.letters.entry(account).or_default();
        own.insert(id.clone(), text.into());
        Some(id)
    }

    fn email(&mut self, verb: &str, arguments: &Value) -> Value {
        let account = arguments["accountId"].as_str().unwrap();
        if !self.accounts.contains_key(account) {
            return json!({"error": no("accountNotFound")});
        }
        if verb == "query" {
            let most = arguments["limit"].as_u64().unwrap() as usize;
            let own = self.letters.get(account).into_iter();
            let ids = own.flat_map(BTreeMap::keys).take(most);
            return json!({"ids": ids.collect::<Vec<_>>()});
        }
        if verb == "get" {
            let own = self.letters.get(account).into_iter().flatten();
            let own =
                own.filter(|(id, _)| arguments["ids"].as_array().unwrap().contains(&json!(id)));
            let named = own.map(|(id, text)| {
                let name = text.lines().find_map(|l| l.strip_prefix("Message-ID: <"));
                let name = name.and_then(|n| n.strip_suffix('>'));
                json!({"id": id, "messageId": name.map(|n| [n])})
            });
            return json!({"list": named.collect::<Vec<_>>()});
        }
        self.asked.push(("Email/set".into(), arguments.clone()));
        let (mut gone, mut kept) = (Vec::new(), Map::new());
        let own = self.letters.entry(account.into()).or_default();
        for id in arguments["destroy"].as_array().unwrap() {
            let name = id.as_str().unwrap();
            let there = match self.lies {
                true => own.contains_key(name),
                false => own.remove(name).is_some(),
            };
            match there {
                true => gone.push(id.clone()),
                false => drop(kept.insert(name.into(), no("notFound"))),
            }
        }
        json!({"destroyed": gone, "notDestroyed": kept})
    }

    /// Numbered as the real one does: the highest there is plus one, so a number comes again.
    pub fn add_password(&mut self, account: &str, fields: &Value) -> Result<Value, Value> {
        if !self.accounts.contains_key(account) {
            return Err(no("accountNotFound"));
        }
        self.made += 1;
        let secret = format!("app-password-{:04}", self.made);
        let own = self.passwords.entry(account.into()).or_default();
        let id = own.keys().last().map_or(1, |n| n + 1);
        let mut new = fields.clone();
        new["id"] = id.to_string().into();
        new["secret"] = secret.as_str().into();
        own.insert(id, new);
        Ok(json!({"id": id.to_string(), "secret": secret}))
    }

    /// The tags of the app passwords of all accounts.
    pub fn tags(&self) -> Vec<String> {
        let all = self.passwords.values().flat_map(BTreeMap::values);
        all.map(|p| p["description"].as_str().unwrap().into())
            .collect()
    }

    /// Whether somebody with this secret gets in.
    pub fn lets_in(&self, secret: &str) -> bool {
        self.passwords.iter().any(|(account, own)| {
            let permissions = &self.accounts[account]["permissions"];
            permissions["disabledPermissions"]["authenticate"] != true
                && own.values().any(|p| p["secret"] == secret)
        })
    }

    fn password(&mut self, verb: &str, arguments: &Value) -> Value {
        let account = arguments["accountId"].as_str().unwrap().to_string();
        if verb == "get" {
            let own = self.passwords.get(&account);
            let own = own.into_iter().flat_map(BTreeMap::values);
            let told = own.map(|p| json!({"id": p["id"], "description": p["description"]}));
            return json!({"list": told.collect::<Vec<_>>()});
        }
        self.asked
            .push(("x:AppPassword/set".into(), arguments.clone()));
        let refuses = |what: &str| self.refuses.is_some_and(|word| what.contains(word));
        if let Some(new) = arguments["create"].get("new") {
            if refuses("add-password") {
                return json!({"notCreated": {"new": no("forbidden")}});
            }
            return match self.add_password(&account, new) {
                Ok(made) => json!({"created": {"new": made}}),
                Err(why) => json!({"notCreated": {"new": why}}),
            };
        }
        let id = arguments["destroy"][0].as_str().unwrap();
        if refuses("remove-password") {
            return json!({"notDestroyed": {id: no("forbidden")}});
        }
        let own = self.passwords.entry(account).or_default();
        match own.remove(&id.parse().unwrap()) {
            Some(_) => json!({"destroyed": [id]}),
            None => json!({"notDestroyed": {id: no("notFound")}}),
        }
    }

    fn set(&mut self, method: &str, arguments: &Value) -> Value {
        if method == "x:QueuedMessage/set" {
            return self.change_queued(arguments);
        }
        self.asked.push((method.into(), arguments.clone()));
        let refuses = self.refuses;
        let refused = |what: &Value| match refuses {
            Some(word) if what.to_string().contains(word) => Err(no("forbidden")),
            _ => Ok(()),
        };
        let mut answer = json!({});
        for (tag, fields) in arguments["create"].as_object().into_iter().flatten() {
            let made = refused(fields).and_then(|()| match method {
                "x:Domain/set" => self.add_domain(fields.clone()),
                _ => self.add_account(fields.clone()),
            });
            match made {
                Ok(id) => answer["created"] = json!({tag: {"id": id}}),
                Err(why) => answer["notCreated"] = json!({tag: why}),
            }
        }
        for (id, fields) in arguments["update"].as_object().into_iter().flatten() {
            match refused(fields).and_then(|()| self.update(method, id, fields)) {
                Ok(()) => answer["updated"] = json!({id: null}),
                Err(why) => answer["notUpdated"] = json!({id: why}),
            }
        }
        for id in arguments["destroy"].as_array().into_iter().flatten() {
            let id = id.as_str().unwrap();
            match self.destroy(method, id) {
                Ok(()) => answer["destroyed"] = json!([id]),
                Err(why) => answer["notDestroyed"] = json!({id: why}),
            }
        }
        answer
    }

    fn answer(&mut self, method: &str, arguments: &Value) -> Value {
        let (kind, verb) = method.split_once('/').unwrap();
        if kind == "Email" {
            if self.refuses.is_some_and(|word| method.contains(word)) {
                return json!({"error": no("forbidden")});
            }
            return self.email(verb, arguments);
        }
        if kind == "x:AppPassword" {
            return self.password(verb, arguments);
        }
        if verb == "set" {
            return self.set(method, arguments);
        }
        if method == "x:QueuedMessage/query" && arguments.get("sort").is_some() {
            return self.waiting(arguments);
        }
        let objects: Vec<Value> = match kind {
            "x:Domain" => self.domains.values().rev().cloned().collect(),
            "x:Account" => self.accounts.values().rev().cloned().collect(),
            _ => self.queued.clone(),
        };
        if verb == "query" {
            let from = arguments["position"].as_u64().unwrap() as usize;
            let filter = arguments["filter"].as_object();
            let meant = |o: &&Value| filter.is_none_or(|f| f.iter().all(|(k, v)| o[k] == *v));
            let found = objects.iter().filter(meant).skip(from);
            let ids = found.map(|o| o["id"].clone());
            // Pages, and not many on one.
            return json!({"ids": ids.take(60).collect::<Vec<_>>()});
        }
        let asked = arguments["ids"].as_array().unwrap();
        let shown = |o: &Value| -> Value {
            let names = arguments["properties"].as_array().unwrap().iter();
            let names = names.map(|n| n.as_str().unwrap());
            let fields: Map<_, _> = names.map(|n| (n.to_string(), o[n].clone())).collect();
            fields.into()
        };
        let list = objects.iter().filter(|o| asked.contains(&o["id"]));
        json!({"list": list.map(shown).collect::<Vec<_>>()})
    }

    /// Everything but the ids: accounts by address, and the domains.
    pub fn plain(&self) -> BTreeMap<String, Value> {
        let named = |(name, domain): (String, String)| {
            format!("{name}@{}", self.domains[&domain]["name"].as_str().unwrap())
        };
        let mut out = BTreeMap::new();
        for account in self.accounts.values() {
            let mut addresses: Vec<String> = places(account).into_iter().map(named).collect();
            let main = addresses.pop().unwrap();
            addresses.sort();
            let mut kept = account.clone();
            kept["aliases"] = addresses.into();
            for id in ["id", "domainId", "credentials"] {
                kept.as_object_mut().unwrap().remove(id);
            }
            out.insert(main, kept);
        }
        for domain in self.domains.values() {
            let mut kept = domain.clone();
            kept.as_object_mut().unwrap().remove("id");
            out.insert(domain["name"].as_str().unwrap().into(), kept);
        }
        out
    }
}

impl Default for Vm {
    fn default() -> Self {
        Self::new()
    }
}

impl Vm {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State::new()),
            calls: AtomicUsize::new(0),
            cut: Mutex::new(None),
        }
    }
}

impl Dial for &'static Vm {
    type Stream = DuplexStream;
    async fn dial(&self) -> Result<DuplexStream> {
        let vm: &'static Vm = self;
        let call = vm.calls.fetch_add(1, Ordering::Relaxed) + 1;
        let cut = vm.cut.lock().unwrap().filter(|(at, _)| *at == call);
        let cut = cut.map(|(_, how)| how);
        if cut == Some(Cut::Unsent) {
            bail!("cut");
        }
        let (ours, mut theirs) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            // The host may think better of it before it says anything.
            let Ok((_, _, body)) = request(&mut theirs).await else {
                return;
            };
            let call = &body["methodCalls"][0];
            let method = call[0].as_str().unwrap();
            let mut answer = vm.state.lock().unwrap().answer(method, &call[1]);
            if cut.is_none() {
                // A call refused as a whole is answered by another name.
                let (method, answer) = match answer.get_mut("error") {
                    Some(why) => ("error", why.take()),
                    None => (method, answer),
                };
                let answer = json!({"methodResponses": [[method, answer, "0"]]});
                let _ = theirs
                    .write_all(response(&answer.to_string()).as_bytes())
                    .await;
            }
        });
        Ok(ours)
    }
}
