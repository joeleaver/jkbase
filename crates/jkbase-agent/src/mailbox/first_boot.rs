//! What happens before Stalwart serves anyone (design §3.3).
//!
//! 1. Unless this disk already has these settings: Stalwart runs in recovery mode, answering on
//!    loopback to an administrator that exists for that process alone; the settings and the two
//!    accounts of ours are put in; it is stopped.
//! 2. If the disk was put back from a copy, one run makes every client start over.
//! 3. Only then may the caller start it to serve.
//!
//! Each step is recorded once done, and can be repeated if it wasn't. Any failure is an `Err`, on
//! which nothing may be served: a mail server with half its settings has open doors.

use super::jmap::{Client, HttpStatus};
use super::settings::{self, Ids, Settings};
use super::{Paths, Run, manifest};
use crate::container_supervisor::{ServerManifest, off_runtime};
use anyhow::{Context, Result, bail};
use hyper::StatusCode;
use jkbase_common::mailbox::{
    HOST_ACCOUNT, HOST_ROLE, HTTP_PORT, INTERNAL_DOMAIN, MAILBOX_ROLE, MailboxFacts, PROBE_ACCOUNT,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::time::Duration;
use tokio::process::Child;
use tokio::time::Instant;
use tracing::{info, warn};

/// The recovery administrator's name, which only its random password makes useful.
pub(super) const RECOVERY_ADMIN: &str = "admin";

/// The only address the host's account may sign in from: the host's end of the VM's bridge.
const HOST_ADDRESS: &str = "172.16.0.1/32";

/// Until recovery mode answers. It opens the store first, and after a hard stop replays its log.
const START_TIMEOUT: Duration = Duration::from_secs(180);
/// Until it has stopped, having written everything out.
const STOP_TIMEOUT: Duration = Duration::from_secs(60);
/// One pass over every account.
const RESTORE_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Changes when [`accounts`] or [`settings::apply`] puts in something else than before, so that
/// disks from before get it too.
const ACCOUNTS_VERSION: u32 = 1;

/// What this disk has had done to it, in the agent's own directory on it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct State {
    /// [`Wanted::hash`] of the settings applied; `None` from before they are touched until they
    /// are whole again.
    #[serde(default)]
    applied: Option<String>,
    /// For people: the settings file's own version.
    #[serde(default)]
    settings_version: Option<u32>,
    /// The last [`MailboxFacts::restored_at`] dealt with.
    #[serde(default)]
    restored_at: Option<u64>,
}

impl State {
    const FILE: &'static str = "applied.json";

    /// Unreadable counts as nothing done: every step can be repeated.
    fn read(dir: &Path) -> Self {
        std::fs::read(dir.join(Self::FILE))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// [`Self::write`], which waits for the disk, off the runtime.
    async fn record(&self, dir: &Path) -> Result<()> {
        let (state, dir) = (self.clone(), dir.to_path_buf());
        off_runtime(move || state.write(&dir)).await?
    }

    /// On disk when it returns, whole or not at all.
    fn write(&self, dir: &Path) -> Result<()> {
        let write = || -> std::io::Result<()> {
            use std::io::Write;
            std::fs::create_dir_all(dir)?;
            let new = dir.join("applied.new");
            let mut file = std::fs::File::create(&new)?;
            file.write_all(&serde_json::to_vec(self)?)?;
            file.sync_all()?;
            std::fs::rename(&new, dir.join(Self::FILE))?;
            std::fs::File::open(dir)?.sync_all()
        };
        write().context("record what was applied")
    }
}

/// The settings of this layer and this boot's facts.
struct Wanted {
    settings: Settings,
    hash: String,
}

impl Wanted {
    fn read(facts: &MailboxFacts, paths: &Paths) -> Result<Self> {
        let read = |name: &str| {
            std::fs::read(paths.layer_seen.join(name)).with_context(|| format!("read layer {name}"))
        };
        let bytes = read("settings.json")?;
        // What the bake wrote of its inputs: a new program or new spam rules count as new
        // settings, though the file is the same.
        let build = read("build.json")?;
        let settings = serde_json::from_slice(&bytes).context("parse layer settings.json")?;
        let mut hash = Sha256::new();
        for part in [
            &ACCOUNTS_VERSION.to_le_bytes()[..],
            &bytes,
            &build,
            facts.hostname.as_bytes(),
            facts.source_url.as_bytes(),
            facts.admin_secret.as_bytes(),
        ] {
            hash.update((part.len() as u64).to_le_bytes());
            hash.update(part);
        }
        Ok(Self {
            settings,
            hash: format!("{:x}", hash.finalize()),
        })
    }
}

/// Bring the disk to where Stalwart may serve from it. `launch` starts the program with a
/// manifest; at most one runs at a time, and none when this returns.
pub(crate) async fn prepare<L>(
    facts: &MailboxFacts,
    paths: &Paths,
    launch: impl Fn(ServerManifest) -> L,
) -> Result<()>
where
    L: Future<Output = Result<Child>>,
{
    let (wanted, mut state) = {
        let (facts, paths) = (facts.clone(), paths.clone());
        let read = move || (Wanted::read(&facts, &paths), State::read(&paths.state_dir));
        off_runtime(read).await?
    };
    let wanted = wanted?;
    // The program would only log that it lacks the role, and send what the copy's queue has.
    if facts.hold_queue && !wanted.settings.can_hold_queue() {
        let version = wanted.settings.version;
        bail!("this mail layer (settings {version}) can't hold a restored disk's queue");
    }
    if state.applied.as_deref() != Some(&wanted.hash) {
        let version = wanted.settings.version;
        info!(version, "applying mail settings");
        state.applied = None;
        state.record(&paths.state_dir).await?;

        let run = Run::Recovery {
            admin_password: random_secret()?,
        };
        let mut child = launch(manifest(&run, facts, paths)).await?;
        let applied = apply(&mut child, &wanted.settings, &run, facts, paths).await;
        // Stopped either way, and applied only if it also wrote everything out.
        let stopped = stop(&mut child).await;
        applied?;
        stopped?;

        state.applied = Some(wanted.hash);
        state.settings_version = Some(version);
        state.record(&paths.state_dir).await?;
        info!(version, "mail settings applied");
    }

    if let Some(at) = facts.restored_at
        && state.restored_at != Some(at)
    {
        info!("disk was restored: making mail clients start over");
        let mut child = launch(manifest(&Run::AfterRestore { at }, facts, paths)).await?;
        let status = match tokio::time::timeout(RESTORE_TIMEOUT, child.wait()).await {
            Ok(status) => status?,
            Err(_) => {
                kill(&mut child).await;
                bail!("after-restore run took more than {RESTORE_TIMEOUT:?}");
            }
        };
        if !status.success() {
            bail!("after-restore run failed: {status}");
        }
        state.restored_at = Some(at);
        state.record(&paths.state_dir).await?;
    }
    Ok(())
}

async fn apply(
    child: &mut Child,
    settings: &Settings,
    run: &Run,
    facts: &MailboxFacts,
    paths: &Paths,
) -> Result<()> {
    let Run::Recovery { admin_password } = run else {
        bail!("settings are applied in recovery mode only");
    };
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, HTTP_PORT));
    let client = Client::new(addr, RECOVERY_ADMIN, admin_password);

    until_it_answers(child, &client).await?;
    let ids = settings::apply(settings, &client, facts, paths).await?;
    accounts(&client, &ids, facts).await
}

async fn until_it_answers(child: &mut Child, client: &Client) -> Result<()> {
    let deadline = Instant::now() + START_TIMEOUT;
    while let Err(e) = client.list("x:Role").await {
        if let Some(status) = child.try_wait()? {
            bail!("the mail server ended in recovery mode: {status}");
        }
        // It has its administrator before it listens, so asking again gets the same answer.
        let status = e.downcast_ref::<HttpStatus>();
        if status.is_some_and(|s| s.0 == StatusCode::UNAUTHORIZED) {
            return Err(e).context("the mail server refuses its recovery administrator");
        }
        if Instant::now() >= deadline {
            return Err(e).context("the mail server didn't answer in recovery mode");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(())
}

/// The two accounts that are ours. Not in the settings file, because of their passwords.
async fn accounts(client: &Client, ids: &Ids, facts: &MailboxFacts) -> Result<()> {
    let id = |kind: &str, name: &str| {
        ids.get(&(kind.to_string(), name.to_string()))
            .cloned()
            .with_context(|| format!("the settings don't make {kind} '{name}'"))
    };
    let domain = id("x:Domain", INTERNAL_DOMAIN)?;
    let there = client
        .find("x:Account", json!({ "domainId": domain }))
        .await?;
    for (name, role, secret, only_from, disk) in [
        (
            HOST_ACCOUNT,
            HOST_ROLE,
            facts.admin_secret.clone(),
            HOST_ADDRESS,
            1u64 << 20,
        ),
        // Nobody signs in: not with a password nobody has, nor from loopback.
        (
            PROBE_ACCOUNT,
            MAILBOX_ROLE,
            random_secret()?,
            "127.0.0.1/32",
            64 << 20,
        ),
    ] {
        let mut account = json!({
            "roles": { "@type": "Custom", "roleIds": { id("x:Role", role)?: true } },
            "credentials": { "0": {
                "@type": "Password",
                "secret": secret,
                "allowedIps": { only_from: true },
            } },
            "quotas": { "maxDiskQuota": disk },
        });
        match there.iter().find(|a| a["name"] == name) {
            Some(a) => {
                let id = a["id"].as_str().context("an account without an id")?;
                client.update("x:Account", id, account).await?;
            }
            None => {
                account["@type"] = "User".into();
                account["name"] = name.into();
                account["domainId"] = Value::from(domain.as_str());
                client.create("x:Account", account).await?;
            }
        }
    }
    Ok(())
}

/// Ask it to end, and wait until it has. One that has to be killed may not have written what it
/// said yes to, so that is an error.
pub(super) async fn stop(child: &mut Child) -> Result<()> {
    if let Some(status) = child.try_wait()? {
        bail!("the mail server ended by itself in recovery mode: {status}");
    }
    let pid = child.id().context("no process to stop")?;
    // SAFETY: `pid` is our own child and not yet waited for, so it can't be another process.
    if unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) } != 0 {
        warn!(error = %std::io::Error::last_os_error(), "signal the mail server");
    }
    match tokio::time::timeout(STOP_TIMEOUT, child.wait()).await {
        Ok(status) => match status? {
            s if s.success() => Ok(()),
            s => bail!("the mail server didn't stop cleanly: {s}"),
        },
        Err(_) => {
            kill(child).await;
            bail!("the mail server didn't stop in {STOP_TIMEOUT:?}");
        }
    }
}

async fn kill(child: &mut Child) {
    if let Err(e) = child.kill().await {
        warn!(error = %e, "kill the mail server");
    }
}

/// 32 random bytes, as text.
fn random_secret() -> Result<String> {
    use base64::Engine;
    use std::io::Read;
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .context("read /dev/urandom")?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn facts() -> MailboxFacts {
        MailboxFacts {
            hostname: "mail.example.com".into(),
            source_url: "https://example.com/s".into(),
            admin_secret: "0123456789abcdef0123456789abcdef".into(),
            restored_at: None,
            hold_queue: false,
        }
    }

    fn paths(dir: &Path) -> Paths {
        std::fs::write(dir.join("settings.json"), r#"{"version":3,"steps":[]}"#).unwrap();
        std::fs::write(dir.join("build.json"), "{}").unwrap();
        Paths {
            layer: "/opt/stalwart".into(),
            data: "/data".into(),
            layer_seen: dir.into(),
            state_dir: dir.join("state"),
        }
    }

    /// Stands in for the program: runs `sh -c <script>` and notes how it was asked to run.
    struct Fake<'a>(RefCell<Vec<ServerManifest>>, &'a str);

    impl Fake<'_> {
        async fn launch(&self, m: ServerManifest) -> Result<Child> {
            self.0.borrow_mut().push(m);
            let child = tokio::process::Command::new("sh")
                .args(["-c", self.1])
                .spawn()?;
            Ok(child)
        }
    }

    #[test]
    fn everything_the_settings_come_from_is_in_the_hash() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let base = Wanted::read(&facts(), &paths).unwrap().hash;
        assert_eq!(Wanted::read(&facts(), &paths).unwrap().hash, base);

        let mut seen = vec![base];
        let mut differs = |f: &MailboxFacts, what: &str| {
            let hash = Wanted::read(f, &paths).unwrap().hash;
            assert!(!seen.contains(&hash), "{what}");
            seen.push(hash);
        };
        let mut f = facts();
        f.hostname = "mail2.example.com".into();
        differs(&f, "hostname");
        f = facts();
        f.source_url = "https://example.com/t".into();
        differs(&f, "source_url");
        f = facts();
        f.admin_secret = "fedcba9876543210fedcba9876543210".into();
        differs(&f, "admin_secret");
        std::fs::write(dir.path().join("build.json"), r#"{"commit":"b"}"#).unwrap();
        differs(&facts(), "build");
        std::fs::write(
            dir.path().join("settings.json"),
            r#"{"version":4,"steps":[]}"#,
        )
        .unwrap();
        differs(&facts(), "settings");
    }

    /// The record is read from the data disk, here a pipe that nothing comes out of for a while: the
    /// one thread of this test's runtime has to go on for its end.
    #[tokio::test]
    async fn a_disk_that_hangs_holds_up_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        std::fs::create_dir(&paths.state_dir).unwrap();
        let record = paths.state_dir.join(State::FILE);
        let name = std::ffi::CString::new(record.to_str().unwrap()).unwrap();
        // SAFETY: a live NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let facts = facts();
        let state = State {
            applied: Some(Wanted::read(&facts, &paths).unwrap().hash),
            ..State::default()
        };
        // Lets go by itself after a while, so that this fails rather than hangs.
        let (tell, told) = std::sync::mpsc::channel::<()>();
        let disk = std::thread::spawn(move || {
            let in_time = told.recv_timeout(Duration::from_secs(10)).is_ok();
            std::fs::write(record, serde_json::to_vec(&state).unwrap()).unwrap();
            in_time
        });
        let fake = Fake(Default::default(), "exit 1");
        let meanwhile = async { tell.send(()) };
        let (prepared, _) = tokio::join!(prepare(&facts, &paths, |m| fake.launch(m)), meanwhile);
        prepared.unwrap();
        assert!(disk.join().unwrap(), "the runtime waited for the disk");
    }

    /// A run that never got through must not look applied, not even if an earlier one did.
    #[tokio::test]
    async fn a_failed_run_leaves_the_settings_unapplied_and_the_restore_known() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        State {
            applied: Some("an earlier version".into()),
            settings_version: Some(2),
            restored_at: Some(5),
        }
        .write(&paths.state_dir)
        .unwrap();
        let fake = Fake(Default::default(), "exit 3");
        let e = prepare(&facts(), &paths, |m| fake.launch(m)).await;
        assert!(format!("{:#}", e.unwrap_err()).contains("ended in recovery mode"));
        let state = State::read(&paths.state_dir);
        assert_eq!((state.applied, state.restored_at), (None, Some(5)));
    }

    #[tokio::test]
    async fn a_disk_with_these_settings_starts_nothing_and_a_restore_runs_once() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let mut facts = facts();
        let done = State {
            applied: Some(Wanted::read(&facts, &paths).unwrap().hash),
            settings_version: Some(3),
            restored_at: None,
        };
        done.write(&paths.state_dir).unwrap();

        let fake = Fake(Default::default(), "exit 0");
        prepare(&facts, &paths, |m| fake.launch(m)).await.unwrap();
        assert!(fake.0.borrow().is_empty());

        facts.restored_at = Some(7);
        let failing = Fake(Default::default(), "exit 1");
        assert!(
            prepare(&facts, &paths, |m| failing.launch(m))
                .await
                .is_err()
        );
        prepare(&facts, &paths, |m| fake.launch(m)).await.unwrap();
        prepare(&facts, &paths, |m| fake.launch(m)).await.unwrap();
        let runs = fake.0.borrow();
        assert_eq!(runs.len(), 1, "once per restore, after the failed one");
        assert_eq!(runs[0].cmd.last().unwrap(), "--after-restore=7");
    }

    /// Refused before anything runs on the disk; and the hold is no other settings, or its end would
    /// put them in once more.
    #[tokio::test]
    async fn a_layer_that_cannot_hold_the_queue_is_not_started_in_a_hold() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let mut facts = facts();
        facts.hold_queue = true;
        let fake = Fake(Default::default(), "exit 0");
        let e = prepare(&facts, &paths, |m| fake.launch(m)).await;
        let e = format!("{:#}", e.unwrap_err());
        assert!(e.contains("can't hold a restored disk's queue"), "{e}");
        assert!(fake.0.borrow().is_empty());

        let role =
            r#"{"why":"","only":"x:ClusterRole","key":"name","objects":[{"name":"queue-held"}]}"#;
        let settings = format!(r#"{{"version":5,"steps":[{role}]}}"#);
        std::fs::write(dir.path().join("settings.json"), settings).unwrap();
        let held = Wanted::read(&facts, &paths).unwrap().hash;
        State {
            applied: Some(held.clone()),
            ..State::default()
        }
        .write(&paths.state_dir)
        .unwrap();
        prepare(&facts, &paths, |m| fake.launch(m)).await.unwrap();
        facts.hold_queue = false;
        assert_eq!(Wanted::read(&facts, &paths).unwrap().hash, held);
    }

    /// Answers each connection with the next of these statuses, and says how many it has answered.
    async fn answering(statuses: &'static [&'static str]) -> (Client, Arc<AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = Client::new(listener.local_addr().unwrap(), RECOVERY_ADMIN, "secret");
        let answered = Arc::new(AtomicUsize::new(0));
        let count = answered.clone();
        tokio::spawn(async move {
            for status in statuses {
                let (mut stream, _) = listener.accept().await.unwrap();
                // All of it, or closing would reset the connection before the answer is read.
                let mut asked = Vec::new();
                while !asked.ends_with(b"}") {
                    assert_ne!(stream.read_buf(&mut asked).await.unwrap(), 0);
                }
                let body = r#"{"methodResponses":[["x:Role/get",{"list":[]},"0"]]}"#;
                let answer = format!(
                    "HTTP/1.1 {status}\r\ncontent-length: {}\r\n\r\n{body}",
                    body.len()
                );
                count.fetch_add(1, Ordering::SeqCst);
                stream.write_all(answer.as_bytes()).await.unwrap();
            }
        });
        (client, answered)
    }

    #[tokio::test]
    async fn a_refused_administrator_ends_the_wait_and_a_server_not_ready_does_not() {
        let mut child = tokio::process::Command::new("sleep")
            .arg("60")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let (client, answered) = answering(&["503 Service Unavailable", "200 OK"]).await;
        until_it_answers(&mut child, &client).await.unwrap();
        assert_eq!(answered.load(Ordering::SeqCst), 2);

        let (client, answered) = answering(&["401 Unauthorized", "200 OK"]).await;
        let e = until_it_answers(&mut child, &client).await.unwrap_err();
        let e = format!("{e:#}");
        assert!(e.contains("refuses its recovery administrator"), "{e}");
        assert!(e.contains("401"), "{e}");
        assert_eq!(answered.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn only_a_clean_stop_counts() {
        let start = |script: &str| {
            let child = tokio::process::Command::new("bash")
                .args(["-c", script])
                .stdout(std::process::Stdio::piped())
                .spawn();
            child.unwrap()
        };
        async fn up(child: &mut Child) {
            use tokio::io::AsyncReadExt;
            let mut byte = [0u8];
            let out = child.stdout.as_mut().unwrap();
            out.read_exact(&mut byte).await.unwrap();
        }
        let wait = "echo; while :; do read -t 0.05 <> <(:) || :; done";
        let mut clean = start(&format!("trap 'exit 0' TERM; {wait}"));
        up(&mut clean).await;
        stop(&mut clean).await.unwrap();
        let mut dirty = start(&format!("trap 'exit 4' TERM; {wait}"));
        up(&mut dirty).await;
        assert!(stop(&mut dirty).await.is_err());
        let mut gone = start("exit 0");
        gone.wait().await.unwrap();
        assert!(
            stop(&mut gone).await.is_err(),
            "it ended before it was told"
        );
    }

    #[test]
    fn a_state_file_cut_short_reads_as_nothing_done() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(State::FILE), r#"{"applied":"ab"#).unwrap();
        assert_eq!(State::read(dir.path()), State::default());
    }

    #[test]
    fn secrets_are_long_and_differ() {
        let (a, b) = (random_secret().unwrap(), random_secret().unwrap());
        assert_eq!(a.len(), 43);
        assert_ne!(a, b);
    }
}
