//! P0-JAIL-6, the host's half: no packet of a socket of a jailed VM's process leaves, by any interface,
//! `lo` included, over IPv4 or IPv6. The other half is a seccomp filter (`own_sockets` in
//! `jkbase-orch`), which a VM that an earlier release started doesn't have. Neither leans on the other.
//!
//! A chain of ours, [`CHAIN`], drops by the uid of the socket's owner ([`jail_uids`]). None of them
//! sends anything by itself: a build's fetches too are its guest's, and come by the TAP. **A guest's
//! packets never meet the chain.** They are forwarded, or they are input of the host, and only what the
//! host itself sends passes `OUTPUT`. So never hook it into `POSTROUTING`: what came by a TAP passes
//! there, and may still be booked on the process that has the TAP open.
//!
//! In the table `mangle`, whose `OUTPUT` is before that of `nat` and `filter`: no `ACCEPT` of ufw's or
//! docker's comes first, and a reload of either leaves it alone. It is the first rule there, as an
//! `ACCEPT` before it would end the table.
//!
//! The rules are the host's, not a VM's: made before the first VM is started or taken over, looked at
//! every 30 seconds and before every launch in a jail, which is refused without them. They stay when the
//! server stops, and an older one leaves them alone. Each repair is one transaction a family, so there is
//! no moment without the rules, and no half of them.

use crate::jail_uids;
use anyhow::{Context, Result, bail, ensure};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::Mutex;
use tracing::{error, info};

const CHAIN: &str = "JKJAILOUT";
const HOOK: &str = "OUTPUT";
const EVERY: Duration = Duration::from_secs(30);
/// For one command, the wait for another's lock on the tables included.
const WAIT: Duration = Duration::from_secs(10);

/// The commands of a family of addresses: one that lists, one that takes a transaction.
struct Family {
    list: &'static str,
    restore: &'static str,
}

const V4: Family = Family {
    list: "iptables",
    restore: "iptables-restore",
};
const V6: Family = Family {
    list: "ip6tables",
    restore: "ip6tables-restore",
};

/// The chain's rules, as `iptables -S` writes them.
fn rules() -> Vec<String> {
    let rule = |uids: std::ops::RangeInclusive<u32>| {
        let (first, last) = uids.into_inner();
        let uids = match first == last {
            true => first.to_string(),
            false => format!("{first}-{last}"),
        };
        format!("-A {CHAIN} -m owner --uid-owner {uids} -j DROP")
    };
    jail_uids::all().map(rule).into()
}

fn jump() -> String {
    format!("-A {HOOK} -j {CHAIN}")
}

/// The rules of `chain` in an `iptables -S` of the table.
fn of<'a>(listing: &'a str, chain: &str) -> Vec<&'a str> {
    let start = format!("-A {chain} ");
    let rules = listing.lines().map(str::trim_end);
    rules.filter(|l| l.starts_with(&start)).collect()
}

/// Whether the chain has its rules and nothing else, and is hooked in first and only once.
fn whole(listing: &str) -> bool {
    let (hook, jump) = (of(listing, HOOK), jump());
    of(listing, CHAIN) == rules()
        && hook.first() == Some(&jump.as_str())
        && hook.iter().filter(|r| **r == jump).count() == 1
}

/// What makes a table with this listing whole, for `iptables-restore --noflush`: it empties or makes
/// the chain that is declared, and touches nothing else that isn't named.
fn repair(listing: &str) -> String {
    let jump = jump();
    let mut lines = vec!["*mangle".to_string(), format!(":{CHAIN} - [0:0]")];
    lines.extend(rules());
    for _ in of(listing, HOOK).iter().filter(|r| **r == jump) {
        lines.push(format!("-D {HOOK} -j {CHAIN}"));
    }
    lines.push(format!("-I {HOOK} 1 -j {CHAIN}"));
    lines.push("COMMIT\n".into());
    lines.join("\n")
}

/// Run `cmd` with `input`, and what it says.
async fn run(cmd: &str, args: &[&str], input: &str) -> Result<String> {
    let ran = async {
        let mut child = Command::new(cmd)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let mut stdin = child.stdin.take().context("no stdin")?;
        // One that ends without reading says why by its status.
        let _ = stdin.write_all(input.as_bytes()).await;
        drop(stdin);
        anyhow::Ok(child.wait_with_output().await?)
    };
    let out = tokio::time::timeout(WAIT, ran)
        .await
        .with_context(|| format!("{cmd} doesn't end"))?
        .with_context(|| format!("run {cmd}"))?;
    ensure!(
        out.status.success(),
        "{cmd} {args:?}: {}: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

impl Family {
    async fn listing(&self) -> Result<String> {
        run(self.list, &["-w", "-t", "mangle", "-S"], "").await
    }

    /// Make sure of the rules. `Ok(true)` if they had to be put up.
    async fn stand(&self) -> Result<bool> {
        if whole(&self.listing().await?) {
            return Ok(false);
        }
        // One at a time; whoever waited finds them whole.
        static REPAIR: Mutex<()> = Mutex::const_new(());
        let _one = REPAIR.lock().await;
        let mut listing = self.listing().await?;
        if whole(&listing) {
            return Ok(false);
        }
        // Another program, or a server that hands over to this one, can change the table in between.
        let mut done = Ok(String::new());
        for _ in 0..2 {
            done = run(self.restore, &["-w", "--noflush"], &repair(&listing)).await;
            listing = self.listing().await?;
            if whole(&listing) {
                return Ok(true);
            }
        }
        done?;
        bail!(
            "{}: the rules for the jails' own packets don't read back as they were set",
            self.list
        )
    }
}

/// Whether the kernel has IPv6 at all. Where it has none nobody can have a socket of it, and its tables
/// can't be listed. Any other answer than that counts as yes.
fn has_ipv6() -> bool {
    match std::net::UdpSocket::bind("[::]:0") {
        Err(e) => e.raw_os_error() != Some(libc::EAFNOSUPPORT),
        Ok(_) => true,
    }
}

/// Make sure of the rules of both families. `Ok(true)` if any had to be put up.
async fn stand() -> Result<bool> {
    let v6 = async {
        match has_ipv6() {
            true => V6.stand().await,
            false => Ok(false),
        }
    };
    // Both to their end, whatever the other says.
    let (v4, v6) = tokio::join!(V4.stand(), v6);
    Ok(v4? | v6?)
}

/// Before a launch in a jail as `uid`. An error refuses it.
async fn before_launch(uid: u32) -> Result<()> {
    ensure!(
        jail_uids::all().iter().any(|r| r.contains(&uid)),
        "no firewall rule is for uid {uid}"
    );
    let put_back = stand()
        .await
        .context("the host's rules for the jails' own packets can't be proven")?;
    if put_back {
        error!("the host's rules for the jails' own packets were incomplete; put back");
    }
    Ok(())
}

/// Put the rules up, have every launch in a jail ask for them, and look after them from then on. Call
/// it before any VM is started or taken over. A host they can't be put up on still gets its server:
/// only what needs a jail is refused there.
pub(crate) async fn start() {
    jkbase_orch::jailer::check_host_before_launch(|uid| Box::pin(before_launch(uid)));
    match stand().await {
        // After a reboot, or the first time.
        Ok(true) => info!("put up the host's rules for the jails' own packets"),
        Ok(false) => {}
        Err(e) => cant(&e),
    }
    tokio::spawn(async {
        loop {
            tokio::time::sleep(EVERY).await;
            match stand().await {
                Ok(true) => {
                    error!("the host's rules for the jails' own packets were incomplete; put back");
                }
                Ok(false) => {}
                Err(e) => cant(&e),
            }
        }
    });
}

fn cant(e: &anyhow::Error) {
    error!(error = %format!("{e:#}"),
        "the host's rules for the jails' own packets can't be proven; no VM starts in a jail until they can");
}

#[cfg(test)]
#[path = "vmm_fence_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "vmm_fence_onbox.rs"]
mod onbox;
