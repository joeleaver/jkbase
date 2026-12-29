//! The monthly bandwidth cap. It is held against the traffic of ALL of a project's VMs
//! ([`Store::project_month_to_date`], the figure the usage page shows too), and a project over it
//! has all of them put to sleep: nothing it runs may go on moving bytes. It stays blocked (the wake
//! gate reads the block, and so does what deploys: [`Store::bandwidth_block`]) until the month turns
//! or its cap is raised above what it used.

use crate::hibernate::{Why, hibernate_if_free};
use crate::log_shipper::LogShipper;
use crate::platform::{PlatformState, VmLifecycle};
use crate::vm_identity::{VmRole, vm_id};
use futures_util::StreamExt;
use jkbase_control::store::Store;
use jkbase_proxy::db_relay::DbRelayRegistry;
use jkbase_proxy::edge::StaticEdge;
use jkbase_proxy::files::FilesAddress;
use jkbase_proxy::mail_ports::sessions::MailSessions;
use std::sync::Arc;
use tokio::sync::Mutex;

/// How many projects are put to sleep at a time: each writes its VMs' memory to disk.
const ASLEEP_AT_ONCE: usize = 4;

/// The connections a blocked project's clients hold, which end with its VMs' sleep.
#[derive(Clone, Copy)]
pub(crate) struct Clients<'a> {
    pub(crate) db_relays: Option<&'a Arc<DbRelayRegistry>>,
    pub(crate) mail: &'a MailSessions,
    /// Its static files need no VM: the edge is told, and ends the downloads itself.
    pub(crate) static_edge: Option<&'a StaticEdge>,
    /// Nor do its public files, and it is told whether or not there is a static edge.
    pub(crate) files_address: Option<&'a FilesAddress>,
}

/// Set or clear the block of every project, and put to sleep whatever a blocked one still runs.
pub(crate) async fn enforce_bandwidth_caps(
    platform: &Arc<Mutex<PlatformState>>,
    routing: &jkbase_proxy::RoutingTable,
    shipper: &Arc<LogShipper>,
    clients: Clients<'_>,
    store: &Store,
    projects: &[String],
    now: u64,
) {
    let mut over = Vec::new();
    for id in projects {
        let blocked = store.update_bandwidth_block(id, now);
        if let Ok(over) = blocked {
            if let Some(edge) = clients.static_edge {
                edge.set_over_quota(id, over);
            }
            if let Some(files) = clients.files_address {
                files.set_over_quota(id, over);
            }
        }
        match blocked {
            // Every tick, not only when the block begins: a VM may have been busy or waking then.
            Ok(true) => over.push(id),
            Ok(false) => {}
            // Unknown usage neither blocks a project nor lifts its block.
            Err(e) => {
                tracing::error!(project = %id, error = %e, "bandwidth cap: not checked this tick")
            }
        }
    }
    // Every block is written by now, and a few sleep at a time: a slow one holds up nobody's block.
    futures_util::stream::iter(over)
        .for_each_concurrent(ASLEEP_AT_ONCE, |id| {
            put_to_sleep(id, platform, routing, shipper, clients)
        })
        .await;
}

/// Hibernate every VM of `project` that is up, whatever holds it awake. The caller has written the
/// block, so nothing that is put to sleep, or cut off, here can wake one again.
///
/// The app goes first ([`VmRole::ALL`]'s order), while what it writes to still runs: whatever it
/// was told is written, is. (Only one that was falling asleep already, idle, may still be at it when
/// the database goes.) Then the database connections are ended, and the mail VM's client sessions, so
/// that their clients see them close, rather than hang on a VM that no longer answers.
///
/// A running VM that another operation has is left for a later tick, and so are the VMs after it: it
/// may still write to them. So is a project being deployed, all of it: a deploy holds the app's lock
/// to its end, but its database's only while that boots.
async fn put_to_sleep(
    project: &str,
    platform: &Arc<Mutex<PlatformState>>,
    routing: &jkbase_proxy::RoutingTable,
    shipper: &Arc<LogShipper>,
    clients: Clients<'_>,
) {
    for role in VmRole::ALL {
        let id = vm_id(project, *role);
        let state = {
            let plat = platform.lock().await;
            if plat.deploying.contains(project) {
                return;
            }
            plat.vm_states.get(&id).copied()
        };
        // One that is falling asleep because it is idle would go on running if somebody wanted it.
        let mut busy = false;
        if matches!(state, Some(VmLifecycle::Running | VmLifecycle::Hibernating)) {
            tracing::warn!(vm = %id, "over its project's bandwidth cap; hibernating");
            // A live connection doesn't keep it awake.
            busy = !hibernate_if_free(&id, platform, routing, shipper, Why::MustStop).await;
        }
        match (role, clients.db_relays) {
            (VmRole::App | VmRole::Db, _) if busy => return,
            (VmRole::App, Some(relays)) => {
                relays.cancel_project(project);
            }
            (VmRole::App, None) | (VmRole::Db, _) => {}
            // Busy or not: whoever has it, its clients move no more bytes.
            (VmRole::Mail, _) => {
                clients.mail.cut_vm(&id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adoption::proc_starttime;
    use crate::wake::wake_project;
    use jkbase_control::logstore::LogStore;
    use jkbase_control::store::{Project, ProjectState, month_start_epoch, next_month_start_epoch};
    use jkbase_orch::vm::VmInstance;
    use jkbase_proxy::WakeError;
    use std::sync::LazyLock;

    /// An hour into the month it is, as wakes go by the clock.
    static NOW: LazyLock<u64> =
        LazyLock::new(|| month_start_epoch(jkbase_control::auth::timestamp()) + 3600);

    /// A host whose Firecrackers are `sleep`s without an agent, which a hibernate force-stops.
    struct Host {
        dir: tempfile::TempDir,
        platform: Arc<Mutex<PlatformState>>,
        routing: jkbase_proxy::RoutingTable,
        shipper: Arc<LogShipper>,
        relays: Arc<DbRelayRegistry>,
        mail: Arc<MailSessions>,
        edge: Option<StaticEdge>,
        files: Option<FilesAddress>,
        store: Store,
        projects: Vec<String>,
    }

    impl Host {
        fn new(projects: &[&str]) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open(&dir.path().join("control.redb")).unwrap();
            for id in projects {
                store
                    .create_project(&Project {
                        id: id.to_string(),
                        name: id.to_string(),
                        tenant_id: None,
                        current_version: Some(1),
                        state: ProjectState::Active,
                        vm_ip: None,
                        domains: vec![],
                        generation: None,
                    })
                    .unwrap();
            }
            let logs = dir.path().join("logs");
            Host {
                platform: Arc::new(Mutex::new(PlatformState::for_test(
                    dir.path(),
                    store.clone(),
                ))),
                routing: Default::default(),
                shipper: LogShipper::new(LogStore::new(logs.clone()), logs.join(".cursors.json")),
                relays: DbRelayRegistry::new(),
                mail: MailSessions::new(),
                edge: None,
                files: None,
                projects: projects.iter().map(|p| p.to_string()).collect(),
                store,
                dir,
            }
        }

        async fn run(&self, vm: &str) -> u32 {
            self.run_until(vm, || {}).await
        }

        /// A running VM; `at_death` is called once its process is gone. Its pid.
        async fn run_until(&self, vm: &str, at_death: impl FnOnce() + Send + 'static) -> u32 {
            let mut child = std::process::Command::new("sleep")
                .arg("60")
                .spawn()
                .unwrap();
            let pid = child.id();
            let started = proc_starttime(pid).unwrap();
            // Reaped as soon as it is killed, as a Firecracker is.
            std::thread::spawn(move || {
                child.wait().unwrap();
                at_death();
            });
            let run = self.dir.path().join("run");
            let mut plat = self.platform.lock().await;
            let handle = VmInstance::adopt(vm, &run, pid, started, None);
            plat.vms.insert(vm.into(), handle);
            plat.vm_states.insert(vm.into(), VmLifecycle::Running);
            plat.vm_incarnations.commit(vm);
            pid
        }

        fn cap(&self, id: &str, bytes: u64) {
            let mut limits = self.store.get_quota(id).unwrap();
            limits.bandwidth_bytes_per_month = bytes;
            self.store.set_quota(id, &limits).unwrap();
        }

        /// `bytes` in and as many out, on one usage row.
        fn moved(&self, row: &str, bytes: u64) {
            let hour = *NOW / 3600 * 3600;
            self.store
                .add_usage(row, hour, 0, bytes, bytes, 0, 60)
                .unwrap();
        }

        async fn tick(&self, now: u64) {
            enforce_bandwidth_caps(
                &self.platform,
                &self.routing,
                &self.shipper,
                Clients {
                    db_relays: Some(&self.relays),
                    mail: &self.mail,
                    static_edge: self.edge.as_ref(),
                    files_address: self.files.as_ref(),
                },
                &self.store,
                &self.projects,
                now,
            )
            .await;
        }

        fn blocked(&self, id: &str) -> bool {
            let status = self.store.get_quota_status(id).unwrap();
            status.is_some_and(|s| s.bandwidth_blocked)
        }

        async fn runs(&self, vm: &str) -> bool {
            let plat = self.platform.lock().await;
            plat.vm_states.get(vm) == Some(&VmLifecycle::Running)
        }

        async fn wake(&self, vm: &str) -> Result<String, WakeError> {
            let (platform, routing) = (self.platform.clone(), self.routing.clone());
            wake_project(
                vm,
                platform,
                routing,
                Default::default(),
                self.shipper.clone(),
            )
            .await
        }
    }

    fn vms_of(project: &str) -> Vec<String> {
        VmRole::ALL.iter().map(|r| vm_id(project, *r)).collect()
    }

    /// The bytes of every VM count, none of them alone being over; then every VM sleeps and none
    /// wakes. A project that only looks like it, and one at its cap exactly, run on.
    #[tokio::test]
    async fn the_traffic_of_all_vms_counts_and_all_of_them_sleep() {
        let h = Host::new(&["bwshop", "bwshop-db", "bwfull"]);
        for id in ["bwshop", "bwshop-db", "bwfull"] {
            for vm in vms_of(id) {
                h.run(&vm).await;
            }
        }
        let vms = vms_of("bwshop");
        for vm in &vms {
            h.moved(vm, 50);
        }
        let all = 100 * vms.len() as u64;
        h.cap("bwshop", all - 1);
        h.moved("bwfull", 50);
        h.cap("bwfull", 100);

        h.tick(*NOW).await;
        assert!(h.blocked("bwshop"));
        for vm in &vms {
            assert!(!h.runs(vm).await, "{vm} sleeps");
            let woke = h.wake(vm).await;
            assert!(matches!(woke, Err(WakeError::OverQuota(_))), "{vm}");
        }
        for id in ["bwshop-db", "bwfull"] {
            assert!(!h.blocked(id), "{id}");
            for vm in vms_of(id) {
                assert!(h.runs(&vm).await, "{vm} runs on");
            }
        }
    }

    /// It would get up again for its next visitor.
    #[tokio::test]
    async fn a_vm_falling_asleep_must_stop_too() {
        let h = Host::new(&["bwdozing"]);
        h.moved("bwdozing", 50);
        h.cap("bwdozing", 10);
        let (_lock, calls) = {
            let mut plat = h.platform.lock().await;
            let lock = plat.vm_locks.try_lock("bwdozing").unwrap();
            plat.vm_states
                .insert("bwdozing".into(), VmLifecycle::Hibernating);
            (lock, plat.sleeps.begin("bwdozing").unwrap())
        };
        h.tick(*NOW).await;
        h.platform.lock().await.sleeps.call_off("bwdozing");
        let wanted = tokio::time::timeout(std::time::Duration::ZERO, calls.wanted()).await;
        assert!(wanted.is_err(), "nobody can call it off now");
    }

    /// An open connection to the database keeps neither VM awake. The app goes first, then the
    /// connection is ended, then the database goes; another project's connection stays.
    #[tokio::test]
    async fn an_open_database_connection_is_ended() {
        let h = Host::new(&["bwrelay", "bwother"]);
        let relay = |id| h.relays.try_register(id, None, "k", 8, 0, 0).unwrap();
        let (_held, ended) = relay("bwrelay");
        let app = h.run("bwrelay").await;
        let (tell, before_db) = std::sync::mpsc::channel();
        let cut = ended.clone();
        h.run_until("bwrelay.db", move || {
            let app_gone = proc_starttime(app).is_none();
            tell.send((app_gone, cut.is_cancelled())).unwrap();
        })
        .await;
        let (_other_held, other) = relay("bwother");
        h.moved("bwrelay.db", 50);
        h.cap("bwrelay", 99);

        h.tick(*NOW).await;
        for vm in vms_of("bwrelay") {
            assert!(!h.runs(&vm).await, "{vm} sleeps");
        }
        let soon = std::time::Duration::from_secs(10);
        assert_eq!(before_db.recv_timeout(soon), Ok((true, true)));
        assert!(!other.is_cancelled());
    }

    /// A busy mail VM sleeps later, but its clients move no more bytes till then.
    #[tokio::test]
    async fn a_busy_mail_vms_sessions_end_at_once() {
        let h = Host::new(&["bwmailbusy"]);
        let from: std::net::SocketAddr = "192.0.2.1:4000".parse().unwrap();
        let session = h.mail.open("bwmailbusy.mail", from, 9, 9).unwrap();
        h.run("bwmailbusy.mail").await;
        h.moved("bwmailbusy.mail", 50);
        h.cap("bwmailbusy", 10);
        let locks = h.platform.lock().await.vm_locks.clone();
        let held = locks.try_lock("bwmailbusy.mail").unwrap();
        h.tick(*NOW).await;
        assert!(session.cut.is_cancelled() && h.runs("bwmailbusy.mail").await);
        drop(held);
        h.tick(*NOW + 60).await;
        assert!(!h.runs("bwmailbusy.mail").await);
    }

    /// A mail program's connection ends with its mail VM's sleep; another project's stays.
    #[tokio::test]
    async fn an_open_mail_session_is_ended() {
        let h = Host::new(&["bwmail", "bwother"]);
        let from: std::net::SocketAddr = "192.0.2.1:4000".parse().unwrap();
        let open = |vm| h.mail.open(vm, from, 9, 9).unwrap();
        let (session, other) = (open("bwmail.mail"), open("bwother.mail"));
        h.run("bwmail.mail").await;
        h.moved("bwmail.mail", 50);
        h.cap("bwmail", 99);

        h.tick(*NOW).await;
        assert!(!h.runs("bwmail.mail").await);
        assert!(session.cut.is_cancelled());
        assert!(!other.cut.is_cancelled());
    }

    /// The static edge hears of a block, and of its end; another project's downloads go on.
    #[tokio::test]
    async fn the_static_edge_is_told() {
        use jkbase_proxy::edge::{EdgeConfig, EdgeMode, ReadLimitsConfig};
        let mut h = Host::new(&["bwedge", "bwother"]);
        let config = EdgeConfig {
            hosting_dir: h.dir.path().to_path_buf(),
            mode: EdgeMode::Serve,
            serve_projects: Default::default(),
            switch: Default::default(),
            sample_one_in: 0,
            max_compares: 1,
            limits: ReadLimitsConfig::default(),
        };
        let edge = StaticEdge::new(config, Default::default()).unwrap();
        h.edge = Some(edge.clone());
        h.moved("bwedge", 50);
        h.cap("bwedge", 10);
        h.tick(*NOW).await;
        assert!(edge.is_over_quota("bwedge") && !edge.is_over_quota("bwother"));
        h.cap("bwedge", 1000);
        h.tick(*NOW + 60).await;
        assert!(!edge.is_over_quota("bwedge"));
    }

    /// The public files address too, with no static edge at all.
    #[tokio::test]
    async fn the_files_address_is_told_without_a_static_edge() {
        use jkbase_control::project_gate::ProjectWriteGates;
        use jkbase_proxy::files::FilesConfig;
        let mut h = Host::new(&["bwfiles", "bwother"]);
        let objects = crate::objectstore_service::ObjectStoreService::new(
            h.dir.path().join("data"),
            h.store.clone(),
            "storage.test".into(),
            Arc::new(ProjectWriteGates::default()),
        );
        let config = FilesConfig::new("example.test");
        let files = FilesAddress::new(config, Arc::new(objects), Default::default()).unwrap();
        h.files = Some(files.clone());
        h.moved("bwfiles", 50);
        h.cap("bwfiles", 10);
        h.tick(*NOW).await;
        assert!(files.is_over_quota("bwfiles") && !files.is_over_quota("bwother"));
        h.cap("bwfiles", 1000);
        h.tick(*NOW + 60).await;
        assert!(!files.is_over_quota("bwfiles"));
    }

    /// One that came up as the block began, or was deployed since, is put to sleep on a later tick.
    #[tokio::test]
    async fn a_vm_that_comes_up_while_blocked_sleeps_on_the_next_tick() {
        let h = Host::new(&["bwlate"]);
        h.moved("bwlate", 50);
        h.cap("bwlate", 10);
        h.tick(*NOW).await;
        assert!(h.blocked("bwlate"));
        for vm in vms_of("bwlate") {
            h.run(&vm).await;
        }
        h.tick(*NOW + 60).await;
        for vm in vms_of("bwlate") {
            assert!(!h.runs(&vm).await, "{vm} sleeps");
        }
    }

    /// A deploy's VM runs before it answers: it is left alone until the deploy is done.
    #[tokio::test]
    async fn a_project_being_deployed_sleeps_once_that_is_done() {
        let h = Host::new(&["bwdeploy"]);
        h.moved("bwdeploy", 50);
        h.cap("bwdeploy", 10);
        for vm in vms_of("bwdeploy") {
            h.run(&vm).await;
        }
        let deploy = h.platform.lock().await.deploying.begin("bwdeploy");
        h.tick(*NOW).await;
        assert!(h.blocked("bwdeploy"));
        for vm in vms_of("bwdeploy") {
            assert!(h.runs(&vm).await, "{vm} runs on");
        }
        drop(deploy);
        h.tick(*NOW + 60).await;
        for vm in vms_of("bwdeploy") {
            assert!(!h.runs(&vm).await, "{vm} sleeps");
        }
    }

    /// Nobody waits for a VM that another operation has. The database goes after the app, so it too
    /// is left until the app is free.
    #[tokio::test]
    async fn a_busy_vm_sleeps_on_a_later_tick() {
        let h = Host::new(&["bwbusy"]);
        h.moved("bwbusy", 50);
        h.cap("bwbusy", 10);
        for vm in vms_of("bwbusy") {
            h.run(&vm).await;
        }
        let held = h.platform.lock().await.vm_locks.try_lock("bwbusy");
        assert!(held.is_some());
        let soon = std::time::Duration::from_secs(5);
        let tick = tokio::time::timeout(soon, h.tick(*NOW)).await;
        tick.expect("no waiting");
        assert!(h.blocked("bwbusy"));
        for vm in vms_of("bwbusy") {
            assert!(h.runs(&vm).await, "{vm} runs on");
        }
        drop(held);
        h.tick(*NOW + 60).await;
        for vm in vms_of("bwbusy") {
            assert!(!h.runs(&vm).await, "{vm} sleeps");
        }
    }

    #[tokio::test]
    async fn a_raised_cap_or_a_new_month_unblocks() {
        let h = Host::new(&["bwfree"]);
        h.moved("bwfree.db", 50);
        for (freed_by_cap, now) in [(true, *NOW), (false, next_month_start_epoch(*NOW))] {
            h.cap("bwfree", 99);
            h.tick(*NOW).await;
            assert!(h.blocked("bwfree"));
            if freed_by_cap {
                h.cap("bwfree", 100);
            }
            h.tick(now).await;
            assert!(!h.blocked("bwfree"), "by cap: {freed_by_cap}");
            for vm in vms_of("bwfree") {
                h.run(&vm).await;
            }
            h.tick(now).await;
            for vm in vms_of("bwfree") {
                assert!(h.runs(&vm).await, "{vm} runs on");
            }
        }
    }

    /// Before any tick of the new month: deploys go ahead then, and so must the wakes they lead to.
    #[tokio::test]
    async fn last_months_block_refuses_no_wake() {
        let h = Host::new(&["bwturn"]);
        h.moved("bwturn", 50);
        h.cap("bwturn", 10);
        h.tick(*NOW).await;
        let mut status = h.store.get_quota_status("bwturn").unwrap().unwrap();
        status.blocked_month = month_start_epoch(status.blocked_month - 1);
        h.store.save_quota_status(&status).unwrap();
        // Past the cap's gate, to the one for a project without content.
        let woke = h.wake("bwturn").await;
        assert!(matches!(woke, Err(WakeError::Gone(_))), "{woke:?}");
    }

    /// Over again already as the month turns: the block goes on, as this month's.
    #[tokio::test]
    async fn a_project_over_in_the_new_month_too_stays_blocked() {
        let h = Host::new(&["bwboth"]);
        h.moved("bwboth", 50);
        h.cap("bwboth", 10);
        h.tick(*NOW).await;
        let hour = next_month_start_epoch(*NOW) / 3600 * 3600;
        h.store.add_usage("bwboth", hour, 0, 11, 0, 0, 60).unwrap();
        h.tick(next_month_start_epoch(*NOW)).await;
        let status = h.store.get_quota_status("bwboth").unwrap().unwrap();
        assert!(status.bandwidth_blocked);
        assert_eq!(
            status.blocked_month,
            month_start_epoch(next_month_start_epoch(*NOW))
        );
    }
}
