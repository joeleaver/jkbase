//! The layer's `settings.json`: ordered steps that bring Stalwart's settings to one known state
//! from any earlier one, so applying them twice, or again after a crash, changes nothing.
//!
//! - `set`: fields of an object there is one of. A field not named keeps what it had, so one that
//!   a later version stops caring about must be named once more with its default.
//! - `only`: these objects of a kind and no others, told apart by the field `key`. The kinds where
//!   an empty list brings Stalwart's defaults back must never be left empty.
//! - `ensure`: the same, but others stay (domains, where customers' are).
//! - `create`: made anew each time (a task to run once).
//!
//! In any string, `${hostname}`, `${source_url}`, `${layer}`, `${data}` and `${internal_domain}`
//! are filled in, and `${id:<kind>:<key>}` is the id of an object an earlier step named.
//! `$${` stands for `${` itself, which Sieve scripts use too.

use super::Paths;
use super::jmap::Client;
use anyhow::{Context, Result, bail};
use jkbase_common::mailbox::{INTERNAL_DOMAIN, MailboxFacts, QUEUE_HELD_ROLE};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::HashMap;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Settings {
    /// For people and logs; whether to apply is decided by a hash of everything.
    pub version: u32,
    pub steps: Vec<Step>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(super) enum Step {
    Set {
        why: String,
        set: String,
        value: Map<String, Value>,
    },
    Only {
        why: String,
        only: String,
        key: String,
        objects: Vec<Map<String, Value>>,
    },
    Ensure {
        why: String,
        ensure: String,
        key: String,
        objects: Vec<Map<String, Value>>,
    },
    Create {
        why: String,
        create: String,
        value: Map<String, Value>,
    },
}

impl Step {
    fn why(&self) -> &str {
        match self {
            Step::Set { why, .. }
            | Step::Only { why, .. }
            | Step::Ensure { why, .. }
            | Step::Create { why, .. } => why,
        }
    }
}

impl Settings {
    /// Whether they make the role a restored disk's server is held by.
    pub fn can_hold_queue(&self) -> bool {
        self.steps.iter().any(|s| match s {
            Step::Only { only, objects, .. } if only == "x:ClusterRole" => {
                objects.iter().any(|o| o["name"] == QUEUE_HELD_ROLE)
            }
            _ => false,
        })
    }
}

/// Ids of the objects earlier steps named, by kind and key.
pub(super) type Ids = HashMap<(String, String), String>;

/// Apply every step in order, stopping at the first one refused.
pub(super) async fn apply(
    settings: &Settings,
    client: &Client,
    facts: &MailboxFacts,
    paths: &Paths,
) -> Result<Ids> {
    let mut run = Applying {
        client,
        fill: Fill {
            facts,
            paths,
            ids: Ids::new(),
        },
    };
    for (n, step) in settings.steps.iter().enumerate() {
        run.step(step)
            .await
            .with_context(|| format!("mail settings, step {} ({})", n + 1, step.why()))?;
    }
    Ok(run.fill.ids)
}

struct Applying<'a> {
    client: &'a Client,
    fill: Fill<'a>,
}

impl Applying<'_> {
    async fn step(&mut self, step: &Step) -> Result<()> {
        match step {
            Step::Set { set, value, .. } => {
                let value = self.fill.object(value)?;
                self.client.update(set, "singleton", value).await
            }
            Step::Create { create, value, .. } => {
                let value = self.fill.object(value)?;
                self.client.create(create, value).await.map(drop)
            }
            Step::Only {
                only, key, objects, ..
            } => self.reconcile(only, key, objects, true).await,
            Step::Ensure {
                ensure,
                key,
                objects,
                ..
            } => self.reconcile(ensure, key, objects, false).await,
        }
    }

    /// Update what is there, create what isn't, then (`only`) remove the rest: last, so that
    /// nothing still points at it.
    async fn reconcile(
        &mut self,
        kind: &str,
        key: &str,
        objects: &[Map<String, Value>],
        only: bool,
    ) -> Result<()> {
        let with_ids = |list: Vec<Value>| -> Vec<(String, Value)> {
            list.into_iter()
                .filter_map(|o| Some((o["id"].as_str()?.to_string(), o)))
                .collect()
        };
        let mut there = match only {
            true => with_ids(self.client.list(kind).await?),
            false => Vec::new(),
        };
        for object in objects {
            let mut object = self.fill.object(object)?;
            let name = object[key]
                .as_str()
                .with_context(|| format!("{kind}: an object without its key '{key}'"))?
                .to_string();
            if !only {
                there = with_ids(self.client.find(kind, json!({ key: name })).await?);
            }
            let found = there.iter().position(|(_, o)| {
                // One that became another variant is replaced, not updated.
                o[key] == object[key] && o.get("@type") == object.get("@type")
            });
            let id = match found {
                Some(i) => {
                    let id = there.swap_remove(i).0;
                    // Its name can't change, and needn't.
                    object.as_object_mut().map(|o| o.remove(key));
                    self.client.update(kind, &id, object).await?;
                    id
                }
                None => self.client.create(kind, object).await?,
            };
            self.fill.ids.insert((kind.to_string(), name), id);
        }
        let rest: Vec<String> = there.into_iter().map(|(id, _)| id).collect();
        // In parts: a set call takes 500 objects.
        if only {
            for part in rest.chunks(200) {
                self.client.destroy(kind, part).await?;
            }
        }
        Ok(())
    }
}

/// Fills in the `${…}` of a value, object keys included.
struct Fill<'a> {
    facts: &'a MailboxFacts,
    paths: &'a Paths,
    ids: Ids,
}

impl Fill<'_> {
    fn object(&self, object: &Map<String, Value>) -> Result<Value> {
        self.value(&Value::Object(object.clone()))
    }

    fn value(&self, value: &Value) -> Result<Value> {
        Ok(match value {
            Value::String(s) => Value::String(self.text(s)?),
            Value::Array(a) => a.iter().map(|v| self.value(v)).collect::<Result<_>>()?,
            Value::Object(o) => Value::Object(
                o.iter()
                    .map(|(k, v)| Ok((self.text(k)?, self.value(v)?)))
                    .collect::<Result<_>>()?,
            ),
            other => other.clone(),
        })
    }

    fn text(&self, text: &str) -> Result<String> {
        let parts = text.split("$${").map(|part| self.names(part));
        Ok(parts.collect::<Result<Vec<_>>>()?.join("${"))
    }

    fn names(&self, text: &str) -> Result<String> {
        if !text.contains("${") {
            return Ok(text.to_string());
        }
        let mut out = text.to_string();
        for (name, value) in [
            ("${hostname}", self.facts.hostname.as_str()),
            ("${source_url}", self.facts.source_url.as_str()),
            ("${layer}", self.paths.layer.as_str()),
            ("${data}", self.paths.data.as_str()),
            ("${internal_domain}", INTERNAL_DOMAIN),
        ] {
            out = out.replace(name, value);
        }
        while let Some(start) = out.find("${") {
            let end = start + out[start..].find('}').context("an unclosed '${'")?;
            let name = &out[start + 2..end];
            // A kind is written `x:Name`, so the key starts after the third colon.
            let id = name
                .strip_prefix("id:x:")
                .and_then(|r| r.split_once(':'))
                .and_then(|(kind, key)| self.ids.get(&(format!("x:{kind}"), key.to_string())));
            let Some(id) = id else {
                bail!("nothing to fill in for '{name}'");
            };
            out.replace_range(start..=end, id);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jkbase_common::mailbox::*;
    use std::path::Path;

    fn shipped() -> Settings {
        serde_json::from_str(include_str!("../../../../images/stalwart/settings.json")).unwrap()
    }

    fn facts() -> MailboxFacts {
        MailboxFacts {
            hostname: "mail.example.com".into(),
            source_url: "https://example.com/s".into(),
            admin_secret: "x".repeat(32),
            restored_at: None,
            hold_queue: false,
        }
    }

    #[test]
    fn fills_in_facts_and_ids_in_values_and_keys_and_nothing_else() {
        let (facts, paths) = (facts(), Paths::in_vm(Path::new("/l")));
        let ids = [(("x:Role".to_string(), "a role".to_string()), "id7".into())];
        let fill = Fill {
            facts: &facts,
            paths: &paths,
            ids: ids.into(),
        };
        let value = json!({"${id:x:Role:a role}": true, "l": ["${data}/blobs", 3], "p": "$1 {x}"});
        assert_eq!(
            fill.value(&value).unwrap(),
            json!({"id7": true, "l": ["/data/blobs", 3], "p": "$1 {x}"})
        );
        let script = "$${envelope.from} at ${hostname}, $${1}";
        let filled = format!("${{envelope.from}} at {}, ${{1}}", facts.hostname);
        assert_eq!(fill.text(script).unwrap(), filled);
        for bad in ["${nothing}", "${id:x:Role:other}", "${id:x:Role", "${id:}"] {
            assert!(fill.text(bad).is_err(), "{bad}");
        }
    }

    fn objects<'a>(settings: &'a Settings, kind: &str) -> &'a [Map<String, Value>] {
        settings
            .steps
            .iter()
            .find_map(|s| match s {
                Step::Only { only, objects, .. } if only == kind => Some(objects.as_slice()),
                Step::Ensure {
                    ensure, objects, ..
                } if ensure == kind => Some(objects.as_slice()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no step for {kind}"))
    }

    /// In a hold the server serves the host as ever and lets nothing out.
    #[test]
    fn the_shipped_file_has_the_role_that_holds_the_queue() {
        let s = shipped();
        assert!(s.can_hold_queue());
        let [role] = objects(&s, "x:ClusterRole") else {
            panic!("one role")
        };
        assert_eq!(role["name"], QUEUE_HELD_ROLE);
        assert_eq!(role["listeners"], json!({"@type": "EnableAll"}));
        let tasks = json!({"@type": "DisableSome", "taskTypes": {"outboundMta": true}});
        assert_eq!(role["tasks"], tasks);
    }

    /// The names and lists the settings share with the host's code are the same in both.
    #[test]
    fn the_shipped_file_matches_the_shared_constants() {
        let s = shipped();
        let port = |name: &str| {
            let l = objects(&s, "x:NetworkListener");
            let l = l.iter().find(|l| l["name"] == name).unwrap();
            l["bind"]
                .as_object()
                .unwrap()
                .keys()
                .next()
                .unwrap()
                .clone()
        };
        assert_eq!(objects(&s, "x:NetworkListener").len(), 4);
        for (name, number) in [
            ("imap", IMAP_PORT),
            ("submission", SUBMISSION_PORT),
            ("lmtp", LMTP_PORT),
            ("http", HTTP_PORT),
        ] {
            assert_eq!(port(name), format!("0.0.0.0:{number}"));
        }

        let roles = objects(&s, "x:Role");
        let permissions = |role: &str| {
            let r = roles.iter().find(|r| r["description"] == role).unwrap();
            let mut p: Vec<String> = r["enabledPermissions"]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect();
            p.sort();
            p
        };
        let mut mailbox: Vec<&str> = [
            APP_PASSWORD_PERMISSIONS,
            RECEIVING_PERMISSIONS,
            EXPORT_PERMISSIONS,
        ]
        .concat();
        mailbox.sort();
        mailbox.dedup();
        assert_eq!(permissions(MAILBOX_ROLE), mailbox);
        assert_eq!(roles.len(), 2);
        assert!(!permissions(HOST_ROLE).is_empty());
        // An export reads, and an app password can't do what only an export may.
        for p in EXPORT_PERMISSIONS {
            let jmap = p.starts_with("jmap") && (p.ends_with("Get") || p.ends_with("Query"));
            // The last lists what is in a collection.
            let dav = [
                "davCalPropFind",
                "davCalGet",
                "davCardPropFind",
                "davCardGet",
            ]
            .contains(p)
                || *p == "davSyncCollection";
            let signs_in = *p == "authenticate";
            assert!(jmap || dav || signs_in || *p == "unlimitedRequests", "{p}");
            assert!(
                signs_in || dav || !APP_PASSWORD_PERMISSIONS.contains(p),
                "{p}"
            );
        }
        // Nothing that manages, reads by JMAP, forwards or shares is in an app password's reach.
        for p in APP_PASSWORD_PERMISSIONS {
            let bad = ["sys", "jmap", "sieve", "pop3", "action", "task", "davFile"];
            assert!(!bad.iter().any(|b| p.starts_with(b)), "{p}");
            assert!(!p.ends_with("Acl") && !p.contains("AclSet"), "{p}");
        }
        assert!(!APP_PASSWORD_PERMISSIONS.contains(&"impersonate"));
    }

    /// No score loses a letter, and the edge's `fail` outweighs all that speaks for one.
    #[test]
    fn the_filter_loses_no_letter_and_files_what_the_edge_says_failed() {
        let s = shipped();
        let set = |kind: &str| {
            let mut steps = s.steps.iter();
            let found = steps.find_map(|s| match s {
                Step::Set { set, value, .. } if set == kind => Some(value),
                _ => None,
            });
            found.unwrap_or_else(|| panic!("no step for {kind}"))
        };
        let spam = set("x:SpamSettings");
        assert_eq!(
            (&spam["scoreDiscard"], &spam["scoreReject"]),
            (&json!(0), &json!(0))
        );
        assert_eq!(spam["enable"], true);

        let [rule] = objects(&s, "x:SpamRule") else {
            panic!("one rule")
        };
        let [tag, always @ ..] = objects(&s, "x:SpamTag") else {
            panic!("a tag")
        };
        assert!(!always.is_empty() && always.iter().all(|t| t["score"] == 0));
        let when = &rule["condition"]["match"]["0"];
        assert_eq!(
            when["if"],
            "name_lower == 'x-jkbase-auth' && value_lower == 'fail'"
        );
        assert_eq!(when["then"], format!("'{}'", tag["tag"].as_str().unwrap()));
        assert_eq!(rule["condition"]["else"], "false");
        assert_eq!(
            (&rule["enable"], &tag["@type"]),
            (&json!(true), &json!("Score"))
        );
        // The layer's rules give at most 8 for a letter each, a few of them at once.
        assert!(tag["score"].as_f64().unwrap() >= 500.0);

        // Both scripts there are run, each on its own port.
        let when = &set("x:MtaStageData")["script"]["match"];
        for (i, port, name) in [
            ("0", "submission", "own-address"),
            ("1", "lmtp", "unproven-sender"),
        ] {
            assert_eq!(when[i]["if"], format!("listener == '{port}'"));
            assert_eq!(when[i]["then"], format!("'{name}'"));
            let mut scripts = objects(&s, "x:SieveSystemScript").iter();
            assert!(scripts.any(|s| s["name"] == name && s["isActive"] == true));
        }
    }

    #[test]
    fn the_probes_address_is_that_of_its_account() {
        assert_eq!(PROBE_ADDRESS, format!("{PROBE_ACCOUNT}@{INTERNAL_DOMAIN}"));
    }

    /// Kinds that Stalwart fills with its defaults when it finds none.
    #[test]
    fn no_kind_with_defaults_is_left_empty() {
        let s = shipped();
        for kind in [
            "x:NetworkListener",
            "x:MtaInboundThrottle",
            "x:MtaRoute",
            "x:MtaTlsStrategy",
            "x:MtaConnectionStrategy",
            "x:MtaVirtualQueue",
            "x:MtaDeliverySchedule",
            "x:MtaQueueQuota",
            "x:Role",
            "x:Tracer",
            "x:Application",
        ] {
            assert!(!objects(&s, kind).is_empty(), "{kind}");
        }
    }

    #[test]
    fn a_misspelt_step_is_refused() {
        for bad in [
            r#"{"version":1,"steps":[{"why":"","set":"x:A","values":{}}]}"#,
            r#"{"version":1,"steps":[{"why":"","only":"x:A","objects":[]}]}"#,
            r#"{"version":1,"steps":[{"set":"x:A","value":{}}]}"#,
            r#"{"version":1,"step":[]}"#,
        ] {
            assert!(serde_json::from_str::<Settings>(bad).is_err(), "{bad}");
        }
    }
}
