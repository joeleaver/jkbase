//! P0-MBX-1: a mail VM can open connections to `172.16.0.1:587` and to nothing else. No internet,
//! DNS, other VM, metadata address or other host port. It answers connections the host opened.
//!
//! Two layers, each keyed by slot (TAP name and address), which don't lean on each other's order or
//! on that of anybody else's rules:
//! - **iptables, table `mangle`**, seen before every `filter` rule and flushed by nobody's script.
//!   These chains only drop: what they let pass still meets `filter` (`JKRUNFW`).
//! - **ebtables, table `nat`, `PREROUTING`**: the first a frame from the guest meets, whether it is
//!   for the host or for another port. It holds even with iptables flushed. The chain's policy is
//!   RETURN, so what it lets pass goes on to `filter` (ebtables(8), `-P`). It lets a frame pass only
//!   with the slot's own MAC and address, so nothing here rests on the source guard in `filter`.
//!
//! Link-local multicast (`01:80:C2:00:00:0x`) meets no `PREROUTING`: the kernel takes it from the
//! TAP itself, not from the bridge. So whatever comes in by the TAP is dropped in `mangle`.
//!
//! The chains are ours alone: a rule in them that no slot has is as bad as a missing one.
//!
//! Installed and read back before the TAP comes up. A slot is cleared before another role gets it.

use super::{run_ebtables, runtime_ebtables_lock, slot_identity};
use anyhow::{Context, Result, ensure};
use std::collections::BTreeSet;
use tracing::warn;

mod notes;

const HOST: &str = "172.16.0.1";
const BRIDGE: &str = "jkbr0";
/// To the host itself, and through it. Two, because an answer to somebody whose connection came
/// through the host must not pass as an answer to the host.
const TO_HOST: &str = "JKMAILFW";
const THROUGH: &str = "JKMAILFWD";
const L2: &str = "JKMAIL_L2";

/// One rule of a chain: its options, without `-A <chain>`.
type Rule = Vec<String>;

fn rule(s: &str) -> Rule {
    s.split_whitespace().map(str::to_string).collect()
}

/// What a rule can name a slot by.
struct Slot {
    tap: String,
    ip: String,
    mac: String,
}

impl Slot {
    fn new(octet: u8) -> Self {
        let (tap, ip, mac) = slot_identity(octet);
        Self { tap, ip, mac }
    }

    /// Whether `rule` names this slot, in whatever way.
    fn named_in(&self, rule: &[String]) -> bool {
        rule.iter()
            .any(|w| *w == self.tap || w.strip_suffix("/32").unwrap_or(w) == self.ip)
    }
}

fn to_host(Slot { tap, ip, .. }: &Slot) -> Vec<Rule> {
    let from = format!("-s {ip} -i {BRIDGE}");
    vec![
        rule(&format!("-i {tap} -j DROP")),
        rule(&format!(
            "{from} -d {HOST} -p tcp -m tcp --dport 587 -j RETURN"
        )),
        // REPLY: only of a connection the host opened, never of one opened from the slot.
        rule(&format!(
            "{from} -p tcp -m conntrack --ctstate ESTABLISHED --ctdir REPLY -j RETURN"
        )),
        rule(&format!("{from} -j DROP")),
    ]
}

fn through(Slot { tap, ip, .. }: &Slot) -> Vec<Rule> {
    vec![
        rule(&format!("-i {tap} -j DROP")),
        rule(&format!("-s {ip} -i {BRIDGE} -j DROP")),
        rule(&format!("-d {ip} -j DROP")),
    ]
}

/// The pins are in what may pass, not in drops before it: a match that doesn't apply to an odd frame
/// then lets nothing through.
fn l2(Slot { tap, ip, mac }: &Slot) -> Vec<Rule> {
    vec![
        rule(&format!(
            "-p ARP -s {mac} -i {tap} --arp-ip-src {ip} --arp-mac-src {mac} -j RETURN"
        )),
        rule(&format!(
            "-p IPv4 -s {mac} -i {tap} --ip-src {ip} --ip-dst {HOST} --ip-proto tcp -j RETURN"
        )),
        rule(&format!("-i {tap} -j DROP")),
    ]
}

/// `word` as `aa:fc:00:00:00:07` if it is a MAC: it is written in capitals here, printed small, and
/// by some versions without leading zeros.
fn mac_of(word: &str) -> Option<String> {
    let bytes: Option<Vec<_>> = word
        .split(':')
        .map(|b| u8::from_str_radix(b, 16).ok().map(|b| format!("{b:02x}")))
        .collect();
    bytes.filter(|b| b.len() == 6).map(|b| b.join(":"))
}

/// A rule as a set of options, so that a listing may order and write them its own way.
fn normal(rule: &[String]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut option = String::new();
    for word in rule {
        // `!` belongs to the option after it.
        if (word.starts_with('-') || word == "!") && option != "!" && !option.is_empty() {
            out.insert(std::mem::take(&mut option));
        }
        let word = match word.as_str() {
            "0x800" | "0x0800" | "ipv4" => "IPv4",
            "0x806" | "0x0806" | "arp" => "ARP",
            w => w.strip_suffix("/32").unwrap_or(w),
        };
        let mac = mac_of(word);
        let word = mac.as_deref().unwrap_or(word);
        if !option.is_empty() {
            option.push(' ');
        }
        option.push_str(word);
    }
    out.insert(option);
    out
}

/// The rules of `chain` in a listing: `iptables -S`, or for `None` an `ebtables -L` of that one
/// chain, whose lines have no `-A`.
fn listed(listing: &str, chain: Option<&str>) -> Vec<Rule> {
    listing
        .lines()
        .filter_map(|l| {
            let words = rule(l);
            match chain {
                Some(c) if words.first()? == "-A" && words.get(1)? == c => {
                    Some(words[2..].to_vec())
                }
                Some(_) => None,
                None => (words.first()?.starts_with('-') || words[0] == "!").then_some(words),
            }
        })
        .collect()
}

/// Whether some slot's fence has this rule, by `rules` for the chain it is in.
fn is_ours(have: &[String], rules: fn(&Slot) -> Vec<Rule>) -> bool {
    (2..=254)
        .map(Slot::new)
        .filter(|s| s.named_in(have))
        .any(|s| rules(&s).iter().any(|r| normal(r) == normal(have)))
}

/// Whether a chain holds exactly the slot's rules in their order, and nothing that is no slot's.
fn whole(have: &[Rule], slot: &Slot, rules: fn(&Slot) -> Vec<Rule>) -> bool {
    have.iter().all(|r| is_ours(r, rules))
        && have
            .iter()
            .filter(|r| slot.named_in(r))
            .map(|r| normal(r))
            .eq(rules(slot).iter().map(|r| normal(r)))
}

/// Where in a chain (from 1, the last first) the rules are that must go once the slot's have been
/// put at its top: the ones it had before, and those that are no slot's.
fn stale(have: &[Rule], slot: &Slot, rules: fn(&Slot) -> Vec<Rule>) -> Vec<usize> {
    let new = rules(slot).len();
    let old = |r: &Rule| slot.named_in(r) || !is_ours(r, rules);
    places(have, |i, r| i >= new && old(r))
}

/// Where in a chain (from 1, the last first, so that deleting one moves none of the others) the
/// rules are that `which` picks.
fn places(have: &[Rule], which: impl Fn(usize, &Rule) -> bool) -> Vec<usize> {
    let picked = have.iter().enumerate().filter(|(i, r)| which(*i, r));
    picked.map(|(i, _)| i + 1).rev().collect()
}

/// Whether the first rule of a built-in chain is `jump`: an ACCEPT before it would end the table
/// there.
fn hooked_first(have: &[Rule], jump: &Rule) -> bool {
    have.first().is_some_and(|f| normal(f) == normal(jump))
}

/// Where in a built-in chain `jump` is, once more, below the one just put first: those that were too
/// far down, which would pile up.
fn older_jumps(have: &[Rule], jump: &Rule) -> Vec<usize> {
    places(have, |i, r| i > 0 && normal(r) == normal(jump))
}

/// The chains in `mangle`: ours, the built-in one it hangs on, a slot's rules.
type L3 = (&'static str, &'static str, fn(&Slot) -> Vec<Rule>);
const L3: [L3; 2] = [(TO_HOST, "INPUT", to_host), (THROUGH, "FORWARD", through)];

fn jump(chain: &str) -> Rule {
    rule(&format!("-j {chain}"))
}

async fn iptables(args: &[&str]) -> Result<String> {
    let mut all = vec!["-w", "-t", "mangle"];
    all.extend_from_slice(args);
    output("iptables", &all).await
}

async fn ebtables(args: &[&str]) -> Result<String> {
    let mut all = vec!["-t", "nat"];
    all.extend_from_slice(args);
    output("ebtables", &all).await
}

async fn output(cmd: &str, args: &[&str]) -> Result<String> {
    let out = tokio::process::Command::new(cmd)
        .args(args)
        .output()
        .await
        .with_context(|| format!("run {cmd}"))?;
    ensure!(
        out.status.success(),
        "{cmd} {args:?}: {}: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn args<'a>(head: &[&'a str], rule: &'a [String]) -> Vec<&'a str> {
    head.iter()
        .copied()
        .chain(rule.iter().map(String::as_str))
        .collect()
}

/// Whether a whole `ebtables -L` listing has `chain`.
fn has_l2_chain(listing: &str) -> bool {
    listing
        .lines()
        .any(|l| l.starts_with(&format!("Bridge chain: {L2},")))
}

/// Whether our chain's policy is RETURN, by an `ebtables-save`. Not by `ebtables -L`: over nf_tables
/// that prints RETURN for any chain that isn't built in, also with an ACCEPT or DROP at its end.
fn l2_returns(saved: &str) -> bool {
    let mut table = "";
    saved.lines().any(|l| {
        if l.starts_with('*') {
            table = l;
        }
        table == "*nat" && l == format!(":{L2} RETURN")
    })
}

/// Whether the slot's fence is complete, by what the kernel lists. An error if it can't be read.
async fn stands(slot: &Slot) -> Result<bool> {
    let listing = iptables(&["-S"]).await?;
    let l3_ok = L3.iter().all(|(chain, hook, rules)| {
        hooked_first(&listed(&listing, Some(hook)), &jump(chain))
            && whole(&listed(&listing, Some(chain)), slot, *rules)
    });
    if !l3_ok || !has_l2_chain(&ebtables(&["-L"]).await?) {
        return Ok(false);
    }
    let chain = ebtables(&["-L", L2]).await?;
    let hook = ebtables(&["-L", "PREROUTING"]).await?;
    Ok(l2_returns(&output("ebtables-save", &[]).await?)
        && hooked_first(&listed(&hook, None), &jump(L2))
        && whole(&listed(&chain, None), slot, l2))
}

/// Put the slot's fence up and prove it stands. `Ok(true)` if it had to be put up. Call before the
/// TAP is up, and again whenever a VM that is running should have it.
pub(crate) async fn put_up(octet: u8) -> Result<bool> {
    // One at a time, for both: a check and what follows from it belong together.
    let _guard = runtime_ebtables_lock().lock().await;
    // Before the first rule, so that no slot has rules and no note.
    notes::write(notes::DIR.as_ref(), octet)?;
    let slot = Slot::new(octet);
    if stands(&slot).await? {
        return Ok(false);
    }
    // The new rules go in at the top before the old ones go, so that a running VM is never without.
    let listing = iptables(&["-S"]).await?;
    for (chain, hook, rules) in L3 {
        if !listing.lines().any(|l| l == format!("-N {chain}")) {
            iptables(&["-N", chain]).await?;
        }
        for (i, r) in rules(&slot).iter().enumerate() {
            iptables(&args(&["-I", chain, &(i + 1).to_string()], r)).await?;
        }
        let have = listed(&iptables(&["-S", chain]).await?, Some(chain));
        for n in stale(&have, &slot, rules) {
            iptables(&["-D", chain, &n.to_string()]).await?;
        }
        let jump = jump(chain);
        if !hooked_first(&listed(&listing, Some(hook)), &jump) {
            iptables(&args(&["-I", hook, "1"], &jump)).await?;
            let have = listed(&iptables(&["-S", hook]).await?, Some(hook));
            for n in older_jumps(&have, &jump) {
                iptables(&["-D", hook, &n.to_string()]).await?;
            }
        }
    }
    if !has_l2_chain(&ebtables(&["-L"]).await?) {
        run_ebtables(&["-t", "nat", "-N", L2]).await?;
    }
    for (i, r) in l2(&slot).iter().enumerate() {
        let place = (i + 1).to_string();
        run_ebtables(&args(&["-t", "nat", "-I", L2, &place], r)).await?;
    }
    let have = listed(&ebtables(&["-L", L2]).await?, None);
    delete_l2(L2, &stale(&have, &slot, l2)).await?;
    run_ebtables(&["-t", "nat", "-P", L2, "RETURN"]).await?;
    let hook = ebtables(&["-L", "PREROUTING"]).await?;
    if !hooked_first(&listed(&hook, None), &jump(L2)) {
        run_ebtables(&args(&["-t", "nat", "-I", "PREROUTING"], &jump(L2))).await?;
        let have = listed(&ebtables(&["-L", "PREROUTING"]).await?, None);
        delete_l2("PREROUTING", &older_jumps(&have, &jump(L2))).await?;
    }
    ensure!(
        stands(&slot).await?,
        "the mail fence of {} doesn't read back as it was set",
        slot.tap
    );
    Ok(true)
}

/// Delete the rules at `places` of an ebtables chain, the last first.
async fn delete_l2(chain: &str, places: &[usize]) -> Result<()> {
    for n in places {
        // A lone number means "from here on" to some versions (ebtables(8), `-D`).
        run_ebtables(&["-t", "nat", "-D", chain, &format!("{n}:{n}")]).await?;
    }
    Ok(())
}

/// Take the slot's fence down, once no mail VM is in the slot, and prove that nothing of it is
/// left: the slot's next VM must not inherit it. Does nothing but look where there is none.
///
/// Every app and database start comes here. If the tables can't be read, that fails only in a slot
/// a mail VM had (`was_mail`, or its note): a host that never ran one doesn't depend on them.
pub(crate) async fn take_down(octet: u8, was_mail: bool) -> Result<()> {
    let _guard = runtime_ebtables_lock().lock().await;
    let slot = Slot::new(octet);
    let mut was_mail = was_mail || notes::may_have(notes::DIR.as_ref(), octet);
    let Some(listing) = readable(iptables(&["-S"]).await, was_mail)? else {
        return Ok(());
    };
    let mine = |have: &[Rule]| places(have, |_, r| slot.named_in(r));
    let mut l3_left = false;
    for (chain, ..) in L3 {
        for n in mine(&listed(&listing, Some(chain))) {
            l3_left = true;
            iptables(&["-D", chain, &n.to_string()]).await?;
        }
    }
    was_mail |= l3_left;
    let Some(tables) = readable(ebtables(&["-L"]).await, was_mail)? else {
        return Ok(());
    };
    if has_l2_chain(&tables) {
        let old = mine(&listed(&ebtables(&["-L", L2]).await?, None));
        delete_l2(L2, &old).await?;
        if !old.is_empty() {
            let left = mine(&listed(&ebtables(&["-L", L2]).await?, None));
            ensure!(left.is_empty(), "{} still has a mail fence", slot.tap);
        }
    }
    if l3_left {
        let listing = iptables(&["-S"]).await?;
        for (chain, ..) in L3 {
            let left = mine(&listed(&listing, Some(chain)));
            ensure!(left.is_empty(), "{} still has a mail fence", slot.ip);
        }
    }
    notes::remove(notes::DIR.as_ref(), octet)
}

/// A listing, `None` if it failed and no mail VM was ever in the slot.
fn readable(listing: Result<String>, was_mail: bool) -> Result<Option<String>> {
    match listing {
        Ok(l) => Ok(Some(l)),
        Err(e) if was_mail => Err(e),
        Err(e) => {
            warn!(error = %format!("{e:#}"), "can't look for a mail fence; this slot never had one");
            Ok(None)
        }
    }
}

#[cfg(test)]
#[path = "mail_fence_tests.rs"]
mod tests;
