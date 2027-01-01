//! The rules' text and their repair, on a table of our own. The real one is `vmm_fence_onbox.rs`'s.

use super::*;

/// The table `mangle` as `iptables-restore --noflush` changes it: `OUTPUT`, and the other chains.
#[derive(Clone, Default)]
struct Table {
    output: Vec<String>,
    chains: Vec<(String, Vec<String>)>,
}

impl Table {
    fn listing(&self) -> String {
        let mut lines = vec!["-P INPUT ACCEPT".into(), "-P OUTPUT ACCEPT".into()];
        lines.extend(self.chains.iter().map(|(name, _)| format!("-N {name}")));
        lines.extend(self.output.iter().map(|r| format!("-A OUTPUT {r}")));
        for (name, rules) in &self.chains {
            lines.extend(rules.iter().map(|r| format!("-A {name} {r}")));
        }
        lines.join("\n") + "\n"
    }

    fn apply(&mut self, text: &str) {
        let mut lines = text.lines();
        assert_eq!(lines.next(), Some("*mangle"));
        assert!(text.ends_with("\nCOMMIT\n"), "nothing is done without it");
        for line in lines.filter(|l| *l != "COMMIT") {
            if let Some(chain) = line.strip_prefix(':') {
                let name = chain.strip_suffix(" - [0:0]").expect("a chain of ours");
                self.chains.retain(|(n, _)| n != name);
                self.chains.push((name.into(), vec![]));
            } else if let Some(rule) = line.strip_prefix("-I OUTPUT 1 ") {
                self.output.insert(0, rule.into());
            } else if let Some(rule) = line.strip_prefix("-D OUTPUT ") {
                let at = self.output.iter().position(|r| r == rule);
                self.output.remove(at.expect("the transaction fails"));
            } else {
                let rule = line.strip_prefix("-A ").expect(line);
                let (name, rule) = rule.split_once(' ').unwrap();
                let chain = self.chains.iter_mut().find(|(n, _)| n == name);
                chain.expect("no such chain").1.push(rule.into());
            }
        }
    }
}

const JUMP: &str = "-j JKJAILOUT";

#[test]
fn the_rules_are_the_jails_uids_and_no_others() {
    assert_eq!(
        rules(),
        [
            "-A JKJAILOUT -m owner --uid-owner 90000 -j DROP",
            "-A JKJAILOUT -m owner --uid-owner 200002-200254 -j DROP",
            "-A JKJAILOUT -m owner --uid-owner 210002-210254 -j DROP",
        ]
    );
}

#[test]
fn whatever_is_wrong_is_put_right_and_others_rules_stay() {
    let others = Table {
        output: vec!["-j VPN".into(), "-p udp -j MARK --set-xmark 0x1".into()],
        chains: vec![("VPN".into(), vec!["-j ACCEPT".into()])],
    };
    assert!(!whole(&others.listing()));
    let mut good = others.clone();
    good.apply(&repair(&others.listing()));
    assert!(whole(&good.listing()), "{}", good.listing());

    let broken = |how: fn(&mut Table)| {
        let mut t = good.clone();
        how(&mut t);
        t
    };
    for (what, mut t) in [
        ("an empty table", Table::default()),
        (
            "flushed",
            broken(|t| t.chains.last_mut().unwrap().1.clear()),
        ),
        (
            "a rule gone",
            broken(|t| drop(t.chains.last_mut().unwrap().1.remove(1))),
        ),
        (
            "passed by inside",
            broken(|t| t.chains.last_mut().unwrap().1.insert(0, "-j RETURN".into())),
        ),
        ("unhooked", broken(|t| drop(t.output.remove(0)))),
        (
            "passed by",
            broken(|t| t.output.insert(0, "-j ACCEPT".into())),
        ),
        ("hooked twice", broken(|t| t.output.push(JUMP.into()))),
        (
            "hooked twice, both too late",
            broken(|t| {
                t.output.insert(0, "-j ACCEPT".into());
                t.output.push(JUMP.into());
            }),
        ),
    ] {
        assert!(!whole(&t.listing()), "{what}");
        let of_others = |t: &Table| {
            let output = t.output.iter().filter(|r| *r != JUMP).cloned();
            let chains = t.chains.iter().filter(|(n, _)| n != CHAIN).cloned();
            (output.collect::<Vec<_>>(), chains.collect::<Vec<_>>())
        };
        let before = of_others(&t);
        t.apply(&repair(&t.listing()));
        assert!(whole(&t.listing()), "{what}: {}", t.listing());
        assert_eq!(of_others(&t), before, "{what}");
    }
}

/// A rule that only looks like the hook is another's, and a chain whose name begins like ours too.
#[test]
fn a_name_that_begins_like_ours_is_not_ours() {
    let listing = "-A OUTPUT -j JKJAILOUT2\n-A JKJAILOUT2 -j ACCEPT\n";
    assert!(!whole(listing));
    assert!(!repair(listing).contains("-D "));
    assert_eq!(of(listing, CHAIN), [""; 0]);
}

/// Fail closed: a role whose uids nobody added to `jail_uids` isn't launched.
#[tokio::test]
async fn a_uid_without_a_rule_is_refused() {
    for uid in [0, 1000, 200_001, 210_255, 220_002] {
        let refused = before_launch(uid).await.unwrap_err();
        assert!(refused.to_string().contains("no firewall rule"), "{uid}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_lock_held_for_a_moment_is_waited_for_and_a_hang_is_not() {
    let busy = |times: u32| {
        let mut left = times;
        persist(move || {
            let held = left > 0;
            left = left.saturating_sub(1);
            async move {
                ensure!(!held, "holding the xtables lock");
                Ok(())
            }
        })
    };
    busy(0).await.unwrap();
    busy(TRIES - 1).await.unwrap();
    let refused = busy(TRIES).await.unwrap_err();
    assert!(refused.to_string().contains("xtables lock"), "{refused}");

    let from = Instant::now();
    persist(std::future::pending).await.unwrap_err();
    assert!(from.elapsed() <= AT_MOST + Duration::from_millis(10));
}
