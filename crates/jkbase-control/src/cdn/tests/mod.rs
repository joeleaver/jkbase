use super::*;
use crate::store::{CdnPurge, Project, ProjectState};
use async_trait::async_trait;
use jkbase_cdn::Certificate;
use jkbase_cdn::stand_in::StandIn;
use jkbase_common::cdn::GB;
use std::sync::atomic::{AtomicBool, Ordering};

mod budget;
mod held;
mod lifecycle;
mod purges;
mod restored;

/// The middle of a month: 2026-09-21.
const NOW: u64 = 1_790_000_000;
const TB: u64 = 1000 * GB;

/// The files address: `<project>.files.test`, and public DNS.
struct Files {
    /// Host → the zone DNS names.
    dns: Mutex<HashMap<String, String>>,
    cert: Mutex<String>,
    /// DNS answers with the old record still, whatever it was changed to.
    slow: AtomicBool,
    missing: AtomicBool,
    /// DNS is changed, and that it was, isn't heard.
    lost: AtomicBool,
}

impl Files {
    fn led(&self, host: &str) -> Option<String> {
        self.dns.lock().unwrap().get(host).cloned()
    }
}

#[async_trait]
impl FilesAddress for Files {
    async fn hostname(&self, id: &str) -> Result<String, String> {
        match self.missing.load(Ordering::Relaxed) {
            true => Err("no files address".into()),
            false => Ok(format!("{id}.files.test")),
        }
    }

    async fn certificate(&self, _: &str) -> Result<Certificate, String> {
        Ok(Certificate {
            chain_pem: self.cert.lock().unwrap().clone(),
            key_pem: Secret::new("k"),
        })
    }

    async fn point_at_zone(&self, host: &str, cname: &str) -> Result<(), String> {
        (self.dns.lock().unwrap()).insert(host.into(), cname.into());
        match self.lost.load(Ordering::Relaxed) {
            true => Err("no answer".into()),
            false => Ok(()),
        }
    }

    async fn point_away(&self, host: &str) -> Result<bool, String> {
        if self.slow.load(Ordering::Relaxed) {
            return Ok(false);
        }
        self.dns.lock().unwrap().remove(host);
        Ok(true)
    }
}

struct World {
    store: Store,
    bunny: Arc<StandIn>,
    files: Arc<Files>,
    cdn: Arc<Cdn>,
    _dir: tempfile::TempDir,
}

impl World {
    /// Projects `a` and `b` with 2 TB each, and `zones` in the pool from 11 up. Zone 99 is
    /// another project's of the same account.
    fn new(zones: u64) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("db.redb")).unwrap();
        (store.cdn_use_mark(&dir.path().join("mark"), NOW)).unwrap();
        let bunny = Arc::new(StandIn::default());
        for z in 11..11 + zones {
            bunny.add_zone(z);
            assert!(store.cdn_add_zone(z, NOW).unwrap());
        }
        let theirs = bunny.add_zone(99);
        bunny.change(theirs, |z| z.cap = 0);
        let files = Arc::new(Files {
            dns: Default::default(),
            cert: Mutex::new("one".into()),
            slow: false.into(),
            missing: false.into(),
            lost: false.into(),
        });
        let cdn = new_cdn(&store, &bunny, &files);
        let w = Self {
            store,
            bunny,
            files,
            cdn,
            _dir: dir,
        };
        for id in ["a", "b"] {
            w.create(id);
            w.store.cdn_set_budget(id, 2 * TB, 0, NOW).unwrap();
        }
        w
    }

    fn create(&self, id: &str) {
        let p = Project {
            id: id.into(),
            name: id.into(),
            tenant_id: Some("t".into()),
            current_version: None,
            state: ProjectState::Stopped,
            vm_ip: None,
            domains: vec![],
            generation: None,
        };
        self.store.create_project(&p).unwrap();
    }

    /// The server died and starts again.
    fn restart(&mut self) {
        self.bunny.mend();
        self.cdn = new_cdn(&self.store, &self.bunny, &self.files);
    }

    async fn on(&self, id: &str) -> Result<(), CdnRefusal> {
        self.cdn.switch_on(id, NOW).await.unwrap()
    }

    fn zone(&self, id: u64) -> jkbase_cdn::stand_in::StandInZone {
        self.bunny.zone(ZoneId::new(id).unwrap())
    }

    fn change(&self, id: u64, f: impl FnOnce(&mut jkbase_cdn::stand_in::StandInZone)) {
        self.bunny.change(ZoneId::new(id).unwrap(), f)
    }

    /// The zone delivered this much this month, says the provider.
    fn delivered(&self, id: u64, bytes: u64) {
        self.change(id, |z| {
            z.usage.delivered = bytes;
            z.usage.by_region = [(jkbase_common::cdn::Region::EuropeNorthAmerica, bytes)].into();
            z.live = bytes < z.cap;
        });
    }

    fn phase(&self, id: &str) -> Option<CdnPhase> {
        self.store.cdn_zone_of(id).unwrap().map(|(_, a)| a.phase)
    }

    fn parked(&self, zone: u64) -> bool {
        let row = self.store.cdn_zone(zone).unwrap().unwrap();
        matches!(row.state, CdnZoneState::Parked { .. })
    }

    /// What must be true at every moment, whatever failed.
    fn check(&self) {
        let theirs = self.zone(99);
        assert!(theirs.wanted.is_none() && theirs.cap == 0 && theirs.hostnames.is_empty());
        let mut names = Vec::new();
        for row in self.store.cdn_zones().unwrap() {
            let z = self.zone(row.zone_id);
            assert_ne!(z.cap, 0, "zone {} without a limit", row.zone_id);
            for h in &z.hostnames {
                assert!(z.wanted.is_some(), "a hostname before the settings");
                let known = match &row.state {
                    CdnZoneState::Assigned(a) => a.hostname.as_ref(),
                    CdnZoneState::Retiring(t) => t.hostname.as_ref(),
                    _ => None,
                };
                assert_eq!(known, Some(&h.name), "a hostname that isn't on record");
                names.push(h.name.clone());
            }
            if matches!(row.state, CdnZoneState::Free) {
                assert!(z.wanted.is_none(), "a free zone was touched");
            }
        }
        // P0-CDN-7: DNS never leads to a zone that has let go of the name.
        for host in self.files.dns.lock().unwrap().keys() {
            assert!(names.contains(host), "{host} dangles");
        }
    }
}

fn new_cdn(store: &Store, bunny: &Arc<StandIn>, files: &Arc<Files>) -> Arc<Cdn> {
    let origin = "origin.test".to_string();
    let mut cdn = Cdn::new(store.clone(), bunny.clone(), files.clone(), origin);
    cdn.dns.as_told = true;
    Arc::new(cdn)
}
