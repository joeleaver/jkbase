//! P0-JAIL-6, the host's half: what a jailed VM's process sends by a socket it has open is dropped, on
//! any interface, `lo` included, over IPv4 and IPv6. The other half is a seccomp filter (`own_sockets`
//! in `jkbase-orch`). Each works without the other, but they don't cover the same: a rule by uid sees
//! only a socket that is some process's file, not one the kernel makes for itself (SMC's and RxRPC's
//! do). The filter refuses the calls that lead to those.
//!
//! A chain of ours, [`CHAIN`], drops by the uid of the socket's owner ([`jail_uids`]). None of them
//! sends anything by itself: a build's fetches too are its guest's, and come by the TAP. **A guest's
//! packets never meet the chain.** They are forwarded, or they are input of the host, and only what the
//! host itself sends passes `OUTPUT`. So never hook it into `POSTROUTING`: what came by a TAP passes
//! there, and may still be booked on the process that has the TAP open.
//!
//! In the table `mangle`, whose `OUTPUT` is before that of `nat` and `filter`: no `ACCEPT` of ufw's or
//! docker's comes first. It is the first rule there, as an `ACCEPT` before it would end the table. A
//! `ufw reload` changes only `filter`, unless `/etc/default/ufw` has `MANAGE_BUILTINS=yes`: then it
//! empties this `OUTPUT` too, and the hook is gone until the next look.
//!
//! The rules are the host's, not a VM's: made before the first VM is started or taken over, looked at
//! every 30 seconds and before every launch in a jail, which is refused without them. Each look tries
//! again for a few seconds ([`persist`]), so a lock that another program holds for a moment refuses
//! nothing. They stay when the server stops, and an older one leaves them alone. Each repair is one
//! transaction a family: it never leaves half of them.

use crate::jail_uids;
use anyhow::{Context, Result, anyhow, ensure};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio::time::{Instant, sleep, timeout_at};
use tracing::{error, info};

const CHAIN: &str = "JKJAILOUT";
const HOOK: &str = "OUTPUT";
const EVERY: Duration = Duration::from_secs(30);
/// For one command to get the lock on the tables, in seconds.
const LOCK_WAIT: &str = "1";
/// For all the tries of one look together: a launch waits for it, and so does the server's start.
const AT_MOST: Duration = Duration::from_secs(5);
const TRIES: u32 = 3;
const PAUSE: Duration = Duration::from_millis(250);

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

/// `once`, until it succeeds: up to [`TRIES`] times, and never longer than [`AT_MOST`].
async fn persist<F: Future<Output = Result<()>>>(mut once: impl FnMut() -> F) -> Result<()> {
    let end = Instant::now() + AT_MOST;
    let mut last = anyhow!("no answer");
    for n in 1..=TRIES {
        match timeout_at(end, once()).await {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(e)) => last = e,
            Err(_) => return Err(last.context(format!("not done within {AT_MOST:?}"))),
        }
        if n < TRIES {
            sleep(PAUSE).await;
        }
    }
    Err(last)
}

/// Run `cmd` with `input`, and what it says. The caller bounds the time; dropped, it is killed.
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
    let out = ran.await.with_context(|| format!("run {cmd}"))?;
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
        run(self.list, &["-w", LOCK_WAIT, "-t", "mangle", "-S"], "").await
    }

    /// Make sure of the rules. `Ok(true)` if they had to be put up.
    async fn stand(&self) -> Result<bool> {
        let put_up = AtomicBool::new(false);
        persist(|| self.stand_once(&put_up)).await?;
        Ok(put_up.into_inner())
    }

    async fn stand_once(&self, put_up: &AtomicBool) -> Result<()> {
        if whole(&self.listing().await?) {
            return Ok(());
        }
        // One at a time; whoever waited finds them whole.
        static REPAIR: Mutex<()> = Mutex::const_new(());
        let _one = REPAIR.lock().await;
        let listing = self.listing().await?;
        if whole(&listing) {
            return Ok(());
        }
        let args = ["-w", LOCK_WAIT, "--noflush"];
        run(self.restore, &args, &repair(&listing)).await?;
        put_up.store(true, Ordering::Relaxed);
        // Another program, or a server that hands over to this one, can change the table in between.
        ensure!(
            whole(&self.listing().await?),
            "{}: the rules for the jails' own packets don't read back as they were set",
            self.list
        );
        Ok(())
    }
}

/// Whether the kernel has IPv6 at all: built without it or booted with `ipv6.disable=1` it knows no such
/// family, and says so to `socket`. Then nobody can have a socket of it, and IPv4's rules are enough.
/// Any other answer counts as yes, and nothing that ip6tables says is asked here: a broken one is an
/// error. So is `disable_ipv6` by sysctl a yes, which takes the addresses and leaves the sockets.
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
            sleep(EVERY).await;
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
