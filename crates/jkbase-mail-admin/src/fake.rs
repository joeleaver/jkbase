//! A mail server as far as the host's calls go: its rules on addresses and domains, no mail. For
//! tests, those of the server too.

use crate::client::Dial;
use anyhow::{Result, bail};
use jkbase_common::mailbox::{HOST_ACCOUNT, INTERNAL_DOMAIN, PROBE_ACCOUNT};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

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
    pub queued: Vec<Value>,
    made: u32,
    /// Every change that was asked for, in order.
    pub asked: Vec<(String, Value)>,
    /// It says no to whatever is about this.
    pub refuses: Option<&'static str>,
    /// It says it destroyed an account, and didn't.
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
            }
            return found.then_some(()).ok_or(no("notFound"));
        }
        let mut used = self.accounts.values().flat_map(places);
        if used.any(|(_, domain)| domain == id) {
            return Err(no("objectIsLinked"));
        }
        self.domains.remove(id).map(drop).ok_or(no("notFound"))
    }

    fn set(&mut self, method: &str, arguments: &Value) -> Value {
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
        if verb == "set" {
            return self.set(method, arguments);
        }
        let objects: Vec<Value> = match kind {
            "x:Domain" => self.domains.values().rev().cloned().collect(),
            "x:Account" => self.accounts.values().rev().cloned().collect(),
            _ => self.queued.clone(),
        };
        if verb == "query" {
            let from = arguments["position"].as_u64().unwrap() as usize;
            let ids = objects.iter().skip(from).map(|o| o["id"].clone());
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
            let answer = vm.state.lock().unwrap().answer(method, &call[1]);
            if cut.is_none() {
                let answer = json!({"methodResponses": [[method, answer, "0"]]});
                let _ = theirs
                    .write_all(response(&answer.to_string()).as_bytes())
                    .await;
            }
        });
        Ok(ours)
    }
}
