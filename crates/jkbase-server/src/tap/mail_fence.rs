//! P0-MBX-1: a mail VM can open connections to `172.16.0.1:587` and to nothing else. No internet,
//! DNS, other VM, metadata address or other host port. It answers connections the host opened.
//!
//! Two layers, each keyed by slot (TAP name and address), which don't lean on each other's order or
//! on that of anybody else's rules:
//! - **iptables, table `mangle`**, seen before every `filter` rule and flushed by nobody's script.
//!   These chains only drop: what they let pass still meets `filter` (`JKRUNFW`).
//! - **ebtables, table `nat`, `PREROUTING`**: the first a frame from the guest meets, whether it is
//!   for the host or for another port. It holds even with iptables flushed. The chain's policy is
//!   RETURN, so what it lets pass goes on to `filter` (ebtables(8), `-P`).
//!
//! Installed and read back before the TAP comes up. A slot is cleared before another role gets it.

use super::{run_ebtables, runtime_ebtables_lock, slot_identity};
use anyhow::{Context, Result, ensure};
use std::collections::BTreeSet;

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

fn to_host(ip: &str) -> Vec<Rule> {
    let from = format!("-s {ip} -i {BRIDGE}");
    vec![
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

fn through(ip: &str) -> Vec<Rule> {
    vec![
        rule(&format!("-s {ip} -i {BRIDGE} -j DROP")),
        rule(&format!("-d {ip} -j DROP")),
    ]
}

fn l2(tap: &str) -> Vec<Rule> {
    vec![
        rule(&format!("-i {tap} -p ARP -j RETURN")),
        rule(&format!(
            "-i {tap} -p IPv4 --ip-dst {HOST} --ip-proto tcp -j RETURN"
        )),
        rule(&format!("-i {tap} -j DROP")),
    ]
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
        if !option.is_empty() {
            option.push(' ');
        }
        option.push_str(word);
    }
    out.insert(option);
    out
}

/// The rules of `chain` in a listing (`iptables -S`, or `ebtables -L` of that one chain, whose
/// lines have no `-A`) that name `key`.
fn listed(listing: &str, chain: Option<&str>, key: &str) -> Vec<Rule> {
    listing
        .lines()
        .filter_map(|l| {
            let words = rule(l);
            let own = match chain {
                Some(c) if words.first()? == "-A" && words.get(1)? == c => words[2..].to_vec(),
                Some(_) => return None,
                None if words.first()?.starts_with('-') => words,
                None => return None,
            };
            let named = own
                .iter()
                .any(|w| w.strip_suffix("/32").unwrap_or(w) == key);
            named.then_some(own)
        })
        .collect()
}

/// Whether what a listing has for this slot is exactly `want`, in its order.
fn same(have: &[Rule], want: &[Rule]) -> bool {
    have.iter()
        .map(|r| normal(r))
        .eq(want.iter().map(|r| normal(r)))
}

/// Whether the first rule of the built-in `hook` jumps to `chain`: an ACCEPT before it would end
/// the table there.
fn hooked_first(listing: &str, hook: Option<&str>, jump: &Rule) -> bool {
    let first = listing.lines().find_map(|l| {
        let words = rule(l);
        match hook {
            Some(h) if words.first()? == "-A" && words.get(1)? == h => Some(words[2..].to_vec()),
            Some(_) => None,
            None if words.first()?.starts_with('-') => Some(words),
            None => None,
        }
    });
    first.is_some_and(|f| normal(&f) == normal(jump))
}

/// Where in the built-in `hook` (from 1) the jumps equal to `jump` are.
fn jumps(listing: &str, hook: &str, jump: &Rule) -> Vec<usize> {
    let head = format!("-A {hook} ");
    let rules = listing.lines().filter_map(|l| l.strip_prefix(&head));
    rules
        .enumerate()
        .filter(|(_, l)| normal(&rule(l)) == normal(jump))
        .map(|(i, _)| i + 1)
        .collect()
}

/// The chains in `mangle`: ours, the built-in one it hangs on, its jump there, a slot's rules.
fn l3(ip: &str) -> [(&'static str, &'static str, Rule, Vec<Rule>); 2] {
    [
        (
            TO_HOST,
            "INPUT",
            rule(&format!("-i {BRIDGE} -j {TO_HOST}")),
            to_host(ip),
        ),
        (
            THROUGH,
            "FORWARD",
            rule(&format!("-j {THROUGH}")),
            through(ip),
        ),
    ]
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

fn slot(octet: u8) -> (String, String) {
    let (tap, ip, _) = slot_identity(octet);
    (tap, ip)
}

/// Whether the slot's fence is complete, by what the kernel lists. An error if it can't be read.
async fn stands(octet: u8) -> Result<bool> {
    let (tap, ip) = slot(octet);
    let listing = iptables(&["-S"]).await?;
    let l3_ok = l3(&ip).iter().all(|(chain, hook, jump, want)| {
        hooked_first(&listing, Some(hook), jump) && same(&listed(&listing, Some(chain), &ip), want)
    });
    if !l3_ok || !has_l2_chain(&ebtables(&["-L"]).await?) {
        return Ok(false);
    }
    let chain = ebtables(&["-L", L2]).await?;
    Ok(chain.contains("policy: RETURN")
        && hooked_first(
            &ebtables(&["-L", "PREROUTING"]).await?,
            None,
            &rule(&format!("-j {L2}")),
        )
        && same(&listed(&chain, None, &tap), &l2(&tap)))
}

/// Put the slot's fence up and prove it stands. `Ok(true)` if it had to be put up. Call before the
/// TAP is up, and again whenever a VM that is running should have it.
pub(crate) async fn put_up(octet: u8) -> Result<bool> {
    // One at a time, for both: a check and what follows from it belong together.
    let _guard = runtime_ebtables_lock().lock().await;
    if stands(octet).await? {
        return Ok(false);
    }
    let (tap, ip) = slot(octet);
    // In iptables the new rules go in before the old ones go, so that a running VM is never without.
    let listing = iptables(&["-S"]).await?;
    for (chain, hook, jump, want) in l3(&ip) {
        if !listing.lines().any(|l| l == format!("-N {chain}")) {
            iptables(&["-N", chain]).await?;
        }
        let old = listed(&listing, Some(chain), &ip);
        for (i, r) in want.iter().enumerate() {
            iptables(&args(&["-I", chain, &(i + 1).to_string()], r)).await?;
        }
        // `-D` takes the first that matches, so delete by place: ours are the first ones.
        delete_after(chain, &ip, want.len(), old.len()).await?;
        if !hooked_first(&listing, Some(hook), &jump) {
            iptables(&args(&["-I", hook, "1"], &jump)).await?;
            // The one that was too far down, if any: else they'd pile up.
            for n in jumps(&iptables(&["-S", hook]).await?, hook, &jump)
                .iter()
                .skip(1)
                .rev()
            {
                iptables(&["-D", hook, &n.to_string()]).await?;
            }
        }
    }
    if !has_l2_chain(&ebtables(&["-L"]).await?) {
        run_ebtables(&["-t", "nat", "-N", L2]).await?;
    }
    run_ebtables(&["-t", "nat", "-P", L2, "RETURN"]).await?;
    for r in listed(&ebtables(&["-L", L2]).await?, None, &tap) {
        run_ebtables(&args(&["-t", "nat", "-D", L2], &r)).await?;
    }
    for r in l2(&tap) {
        run_ebtables(&args(&["-t", "nat", "-A", L2], &r)).await?;
    }
    let jump = rule(&format!("-j {L2}"));
    if !hooked_first(&ebtables(&["-L", "PREROUTING"]).await?, None, &jump) {
        run_ebtables(&args(&["-t", "nat", "-I", "PREROUTING"], &jump)).await?;
    }
    ensure!(
        stands(octet).await?,
        "the mail fence of {tap} doesn't read back as it was set"
    );
    Ok(true)
}

/// Delete the `old` rules naming `ip` that come after its first `keep`.
async fn delete_after(chain: &str, ip: &str, keep: usize, old: usize) -> Result<()> {
    for _ in 0..old {
        let listing = iptables(&["-S", chain]).await?;
        let place = places(&listing, chain, ip);
        let Some(n) = place.get(keep) else { break };
        iptables(&["-D", chain, &n.to_string()]).await?;
    }
    Ok(())
}

/// Where in `chain` (from 1) the rules naming `ip` are.
fn places(listing: &str, chain: &str, ip: &str) -> Vec<usize> {
    let head = format!("-A {chain} ");
    listing
        .lines()
        .filter(|l| l.starts_with(&head))
        .enumerate()
        .filter(|(_, l)| !listed(l, Some(chain), ip).is_empty())
        .map(|(i, _)| i + 1)
        .collect()
}

/// Take the slot's fence down, once no mail VM is in the slot, and prove that nothing of it is
/// left: the slot's next VM must not inherit it. Does nothing but look where there is none.
pub(crate) async fn take_down(octet: u8) -> Result<()> {
    let _guard = runtime_ebtables_lock().lock().await;
    let (tap, ip) = slot(octet);
    let listing = iptables(&["-S"]).await?;
    let mut l3_left = false;
    for (chain, ..) in l3(&ip) {
        let old = listed(&listing, Some(chain), &ip).len();
        delete_after(chain, &ip, 0, old).await?;
        l3_left |= old > 0;
    }
    if has_l2_chain(&ebtables(&["-L"]).await?) {
        for r in listed(&ebtables(&["-L", L2]).await?, None, &tap) {
            run_ebtables(&args(&["-t", "nat", "-D", L2], &r)).await?;
        }
        let left = listed(&ebtables(&["-L", L2]).await?, None, &tap);
        ensure!(left.is_empty(), "{tap} still has a mail fence: {left:?}");
    }
    // Every app and database start comes here, and nearly all find nothing.
    if !l3_left {
        return Ok(());
    }
    let listing = iptables(&["-S"]).await?;
    for (chain, ..) in l3(&ip) {
        let left = listed(&listing, Some(chain), &ip);
        ensure!(left.is_empty(), "{ip} still has a mail fence: {left:?}");
    }
    Ok(())
}

#[cfg(test)]
#[path = "mail_fence_tests.rs"]
mod tests;
