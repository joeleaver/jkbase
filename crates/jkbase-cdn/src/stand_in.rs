//! A provider in memory. It keeps what it is told as Bunny does, can fail or "crash" at any chosen
//! call, before or after doing it, and keeps a list of what was asked, so a test can check order.
//! Each call lets others run first, as one over a network does.

use crate::*;
use async_trait::async_trait;
use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};

#[derive(Clone)]
pub struct StandInZone {
    pub cap: u64,
    pub live: bool,
    pub wanted: Option<Wanted>,
    pub blocked: bool,
    pub hostnames: Vec<ZoneHost>,
    pub foreign_rules: usize,
    pub usage: ZoneUsage,
    /// Settings changed behind our back.
    pub drift: Vec<String>,
}

#[derive(Default)]
struct Inner {
    zones: BTreeMap<ZoneId, StandInZone>,
    calls: Vec<String>,
    /// Counted down by each call; at 0 that call fails, done or not.
    fail_in: Option<(usize, bool)>,
    down: bool,
}

#[derive(Default)]
pub struct StandIn(Mutex<Inner>);

impl StandIn {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// An empty zone as the operator script leaves it.
    pub fn add_zone(&self, id: u64) -> ZoneId {
        let id = ZoneId::new(id).unwrap();
        let zone = StandInZone {
            cap: 1,
            live: true,
            wanted: None,
            blocked: false,
            hostnames: Vec::new(),
            foreign_rules: 0,
            usage: ZoneUsage::default(),
            drift: Vec::new(),
        };
        self.lock().zones.insert(id, zone);
        id
    }

    pub fn zone(&self, id: ZoneId) -> StandInZone {
        self.lock().zones[&id].clone()
    }

    pub fn change(&self, id: ZoneId, f: impl FnOnce(&mut StandInZone)) {
        f(self.lock().zones.get_mut(&id).unwrap())
    }

    pub fn remove_zone(&self, id: ZoneId) {
        self.lock().zones.remove(&id);
    }

    /// The `n`th call from now (0: the next) fails; `done`: after having taken effect.
    pub fn fail_in(&self, n: usize, done: bool) {
        self.lock().fail_in = Some((n, done));
    }

    /// Whether the failure asked for is still to come.
    pub fn still_to_fail(&self) -> bool {
        self.lock().fail_in.is_some()
    }

    pub fn mend(&self) {
        let mut s = self.lock();
        (s.fail_in, s.down) = (None, false);
    }

    /// No call gets through.
    pub fn down(&self) {
        self.lock().down = true;
    }

    /// The calls since the last look, as `<what> <zone>`.
    pub fn calls(&self) -> Vec<String> {
        std::mem::take(&mut self.lock().calls)
    }

    fn call<T>(
        &self,
        what: &'static str,
        zone: Option<ZoneId>,
        f: impl FnOnce(&mut StandInZone) -> T,
    ) -> Result<T, CdnError> {
        let mut s = self.lock();
        let broken = CdnError::Unreachable {
            call: what,
            why: "the stand-in was told to fail",
        };
        if s.down {
            return Err(broken);
        }
        let mut fail = None;
        if let Some((n, done)) = s.fail_in {
            s.fail_in = n.checked_sub(1).map(|n| (n, done));
            fail = (n == 0).then_some(done);
        }
        if fail == Some(false) {
            return Err(broken);
        }
        s.calls.push(match zone {
            Some(z) => format!("{what} {z}"),
            None => what.to_string(),
        });
        // A call without a zone has nothing to change here.
        let mut nothing = StandInZone {
            cap: 0,
            live: false,
            wanted: None,
            blocked: false,
            hostnames: Vec::new(),
            foreign_rules: 0,
            usage: ZoneUsage::default(),
            drift: Vec::new(),
        };
        let z = match zone {
            Some(z) => s
                .zones
                .get_mut(&z)
                .ok_or(CdnError::NotFound { call: what })?,
            None => &mut nothing,
        };
        let out = f(z);
        if fail.is_some() { Err(broken) } else { Ok(out) }
    }
}

fn differences(z: &StandInZone, want: &Wanted) -> Vec<String> {
    let mut out = z.drift.clone();
    match &z.wanted {
        None => out.push("everything".into()),
        Some(h) => {
            for (same, name) in [
                (h.origin_host == want.origin_host, "origin host"),
                (h.origin_secret == want.origin_secret, "origin secret"),
                (h.token_key == want.token_key, "token key"),
                (h.signed_only == want.signed_only, "signed only"),
                (z.blocked == want.blocked, "blocked"),
            ] {
                if !same {
                    out.push(name.into());
                }
            }
        }
    }
    if z.foreign_rules > 0 {
        out.push("a rule that isn't ours".into());
    }
    out
}

#[async_trait]
impl CdnProvider for StandIn {
    async fn read(&self, zone: ZoneId, wanted: Option<&Wanted>) -> Result<Zone, CdnError> {
        tokio::task::yield_now().await;
        self.call("read", Some(zone), |z| Zone {
            id: zone,
            cname: format!("z{zone}.cdn.test"),
            live: z.live,
            cap: z.cap,
            used_this_month: z.usage.delivered,
            hostnames: z.hostnames.clone(),
            rules: z.foreign_rules
                + if z.wanted.is_some() {
                    3
                } else {
                    usize::from(z.blocked)
                },
            blocked: z.blocked,
            has_key: match (&z.wanted, wanted) {
                (Some(has), Some(w)) => has.token_key == w.token_key,
                _ => false,
            },
            differences: wanted.map(|w| differences(z, w)).unwrap_or_default(),
        })
    }

    async fn configure(&self, zone: ZoneId, wanted: &Wanted) -> Result<(), CdnError> {
        tokio::task::yield_now().await;
        self.call("configure", Some(zone), |z| {
            z.wanted = Some(wanted.clone());
            z.blocked = wanted.blocked;
            z.foreign_rules = 0;
            z.drift.clear();
        })
    }

    async fn set_blocked(&self, zone: ZoneId, on: bool) -> Result<(), CdnError> {
        tokio::task::yield_now().await;
        let what = if on { "block" } else { "unblock" };
        self.call(what, Some(zone), |z| z.blocked = on)
    }

    async fn set_cap(&self, zone: ZoneId, cap: Cap) -> Result<(), CdnError> {
        tokio::task::yield_now().await;
        self.call("cap", Some(zone), |z| {
            z.cap = cap.get();
            z.live = z.usage.delivered < z.cap;
        })
    }

    async fn add_hostname(&self, zone: ZoneId, host: &str) -> Result<(), CdnError> {
        tokio::task::yield_now().await;
        if self
            .lock()
            .zones
            .values()
            .any(|z| z.hostnames.iter().any(|h| h.name == host))
        {
            return Err(CdnError::Refused {
                call: "add hostname",
                status: 400,
                code: " hostname_already_registered".into(),
            });
        }
        self.call("add hostname", Some(zone), |z| {
            z.hostnames.push(ZoneHost {
                name: host.into(),
                certificate: false,
                force_https: false,
            })
        })
    }

    async fn set_certificate(
        &self,
        zone: ZoneId,
        host: &str,
        _cert: &Certificate,
    ) -> Result<(), CdnError> {
        tokio::task::yield_now().await;
        self.call("certificate", Some(zone), |z| {
            for h in z.hostnames.iter_mut().filter(|h| h.name == host) {
                (h.certificate, h.force_https) = (true, true);
            }
        })
    }

    async fn remove_hostname(&self, zone: ZoneId, host: &str) -> Result<(), CdnError> {
        tokio::task::yield_now().await;
        self.call("remove hostname", Some(zone), |z| {
            z.hostnames.retain(|h| h.name != host)
        })
    }

    async fn purge_zone(&self, zone: ZoneId) -> Result<(), CdnError> {
        tokio::task::yield_now().await;
        self.call("purge", Some(zone), |_| ())
    }

    async fn purge_file(&self, host: &str, path: &str) -> Result<(), CdnError> {
        tokio::task::yield_now().await;
        self.call("purge file", None, |_| ())?;
        let mut s = self.lock();
        // As Bunny does with an address that is on none of the key's zones.
        let known = s
            .zones
            .values()
            .any(|z| z.hostnames.iter().any(|h| h.name == host));
        if !known {
            return Err(CdnError::Forbidden {
                call: "purge file",
                status: 403,
            });
        }
        s.calls.push(format!("  {host}{path}"));
        Ok(())
    }

    async fn usage(&self, zone: ZoneId, _month: &Month) -> Result<ZoneUsage, CdnError> {
        tokio::task::yield_now().await;
        self.call("usage", Some(zone), |z| z.usage.clone())
    }
}
