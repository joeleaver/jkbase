//! Its queue, by the real one's rules: jkbase-agent's process_test/queue.rs shows those.

use super::*;

const PENDING: [&str; 2] = ["Scheduled", "TemporaryFailure"];

fn pending(recipient: &Value) -> bool {
    PENDING.contains(&recipient["status"]["@type"].as_str().unwrap())
}

/// A letter due since long ago.
pub fn letter(id: &str, from: &str, to: &[&str]) -> Value {
    let due = "2026-12-01T00:00:00Z";
    let to = to.iter().map(|a| {
        let r = json!({"status": {"@type": "Scheduled"}, "retryDue": due, "notifyDue": due,
            "expires": {"@type": "Ttl", "expiresAt": "2026-12-04T00:00:00Z"}});
        (a.to_string(), r)
    });
    json!({"id": id, "returnPath": from, "createdAt": due, "size": 100,
        "recipients": Value::Object(to.collect())})
}

/// The two ways to tell a date that never comes, as the next notice is after the last one: the real one's
/// own, and what it should be.
pub const NEVER: [&str; 2] = ["1970-01-01T00:00:255Z", "1969-12-31T23:59:59Z"];

/// As the index has it, and whatever goes by the clock.
fn real(at: &Value) -> &str {
    let at = at.as_str().unwrap();
    if NEVER.contains(&at) { "9999" } else { at }
}

/// The virtual queue an address goes to, as the settings have it: by its domain, whether or not
/// anybody has the address.
fn queue(address: &str) -> &'static str {
    let ours = ["@a.example", "@b.example", "@jkbase.internal"];
    match ours.iter().any(|d| address.to_lowercase().ends_with(d)) {
        true => "local",
        false => "remote",
    }
}

/// What the index has of a letter: for each queue it is in, the **one** earliest date of all who are
/// pending there. Of anybody else there it says nothing.
pub fn dues(letter: &Value) -> BTreeMap<&'static str, String> {
    let mut dues = BTreeMap::new();
    let all = letter["recipients"].as_object().unwrap().iter();
    for (address, r) in all.filter(|(_, r)| pending(r)) {
        let at = [&r["retryDue"], &r["notifyDue"], &r["expires"]["expiresAt"]];
        let at = at.map(real).into_iter().min().unwrap();
        let due = dues.entry(queue(address)).or_insert(at.to_string());
        *due = due.as_str().min(at).to_string();
    }
    dues
}

impl State {
    /// A page of the ids, by the first of their places between the two dates.
    pub(super) fn waiting(&mut self, arguments: &Value) -> Value {
        let date = |name: &str| arguments["filter"][name].as_str();
        let since = date("dueIsGreaterThanOrEqual").unwrap_or("");
        let until = date("dueIsLessThanOrEqual").unwrap_or("9");
        let mut found: Vec<_> = self
            .queued
            .iter()
            .filter_map(|l| {
                let mut dues = dues(l).into_values();
                let first = dues.by_ref().filter(|d| (since..=until).contains(&&**d));
                Some((first.min()?, l["id"].clone()))
            })
            .collect();
        found.sort_by(|a, b| a.0.cmp(&b.0));
        let number = |name: &str| arguments[name].as_u64().unwrap() as usize;
        let most = number("limit").min(self.page);
        let page = found.iter().skip(number("position")).take(most);
        let ids: Vec<Value> = page.map(|(_, id)| id.clone()).collect();
        if self.busy {
            let lives = |l: &Value| dues(l).values().all(|d| **d < *crate::queue::PARKED);
            if let Some(at) = self.queued.iter().position(lives) {
                self.queued.remove(at);
            }
        }
        let mut said = json!({"ids": ids});
        if most < number("limit") && ids.len() == most {
            said["limit"] = most.into();
        }
        said
    }

    pub(super) fn change_queued(&mut self, arguments: &Value) -> Value {
        self.asked
            .push(("x:QueuedMessage/set".into(), arguments.clone()));
        let (mut done, mut not) = (Map::new(), Map::new());
        for (id, patch) in arguments["update"].as_object().unwrap() {
            if self.refuses.is_some_and(|word| id.contains(word)) {
                not.insert(id.clone(), no("forbidden"));
                continue;
            }
            let Some(at) = self.queued.iter().position(|l| l["id"] == **id) else {
                not.insert(id.clone(), no("notFound"));
                continue;
            };
            done.insert(id.clone(), Value::Null);
            if self.lies {
                continue;
            }
            let recipients = self.queued[at]["recipients"].as_object_mut().unwrap();
            for (path, to) in patch.as_object().unwrap() {
                let mut path = path
                    .split('/')
                    .map(|p| p.replace("~1", "/").replace("~0", "~"));
                assert_eq!(path.next().unwrap(), "recipients");
                let recipient = recipients.get_mut(&path.next().unwrap()).unwrap();
                match path.next() {
                    Some(field) => recipient[field] = to.clone(),
                    None => recipient["status"] = json!({"@type": "PermanentFailure"}),
                }
            }
            // With nobody left it goes, and nobody is told.
            if !recipients.values().any(pending) {
                self.queued.remove(at);
            }
        }
        json!({"updated": done, "notUpdated": not})
    }

    /// Every letter that is due has its turn: `full` ones stay, the rest arrive or are sent, and
    /// the writer hears of who failed.
    pub fn turn(&mut self, full: &[&str]) {
        let now = "2026-12-28T00:00:00Z";
        for letter in &mut self.queued {
            let from = letter["returnPath"].as_str().unwrap().to_string();
            for (address, r) in letter["recipients"].as_object_mut().unwrap() {
                let past = |at: &Value| real(at) <= now;
                if r["status"]["@type"] == "PermanentFailure" && r["told"] != true {
                    r["told"] = true.into();
                    self.notices.push(from.clone());
                }
                if !pending(r) || full.contains(&&**address) {
                    continue;
                }
                if past(&r["notifyDue"]) && past(&r["expires"]["expiresAt"]) {
                    self.notices.push(from.clone());
                }
                if past(&r["retryDue"]) {
                    r["status"] = json!({"@type": "Completed"});
                    self.sent.push(address.clone());
                }
            }
        }
        let waits = |l: &Value| l["recipients"].as_object().unwrap().values().any(pending);
        self.queued.retain(waits);
    }
}
