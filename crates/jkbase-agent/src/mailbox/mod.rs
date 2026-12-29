//! The mail server of a project's `.mail` VM: Stalwart, from its own layer, with its settings
//! applied by this agent before anyone may connect. [`first_boot`] is the sequence, [`settings`]
//! the layer's settings file, [`jmap`] the calls that set them. Supervision is
//! `container_supervisor::mail`.

pub(crate) mod first_boot;
mod jmap;
#[cfg(test)]
mod process_test;
mod settings;
pub(crate) mod wrong_passwords;

use crate::container_supervisor::{ServerManifest, VolumeMount};
use jkbase_common::mailbox::{HTTP_PORT, IMAP_PORT, MailboxFacts, PREFIX, QUEUE_HELD_ROLE};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// The data volume, and where the server sees it.
pub(crate) const DATA_VOLUME: &str = "mailbox";
const DATA_MOUNT: &str = "/data";

/// Read the host-written [`MailboxFacts`]. Absent, malformed or implausible ⇒ `Err`, and no mail
/// server is started: without a management secret it would have one nobody chose.
pub(crate) fn load_facts(serve_dir: &Path) -> anyhow::Result<MailboxFacts> {
    use anyhow::Context;
    let read = |name| match std::fs::read(serve_dir.join(name)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        read => read.map(Some),
    };
    let facts = MailboxFacts::find(read)
        .context("read mail facts")?
        .context("no mail facts")?
        .map_err(anyhow::Error::msg)?;
    facts.validate().map_err(anyhow::Error::msg)?;
    Ok(facts)
}

/// The same files under the two names they have: the server's, inside its own root, and the
/// agent's. In the process test they are one.
#[derive(Debug, Clone)]
pub(crate) struct Paths {
    /// The layer's `opt/stalwart`, as the server sees it.
    pub layer: String,
    /// The data volume, as the server sees it.
    pub data: String,
    /// The layer's `opt/stalwart`, as the agent sees it.
    pub layer_seen: PathBuf,
    /// The agent's own record of what it applied. On the data disk, but outside the volume the
    /// server can write, so that it can't redirect or forge what the agent (root) writes and reads.
    pub state_dir: PathBuf,
}

impl Paths {
    /// The paths in a VM, for the mounted Stalwart layer.
    pub fn in_vm(layer_mountpoint: &Path) -> Self {
        Self {
            layer: format!("/{PREFIX}"),
            data: DATA_MOUNT.to_string(),
            layer_seen: layer_mountpoint.join(PREFIX),
            state_dir: PathBuf::from("/mnt/data/mailbox-state"),
        }
    }
}

/// The ways the one program is started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Run {
    /// Answers only on loopback, to an administrator that exists for this process alone.
    Recovery { admin_password: String },
    /// Makes every client start over after a restore, then exits.
    AfterRestore { at: u64 },
    /// Serves mail. Has no recovery administrator, which would pass every check.
    Serve,
}

/// Names the [`QUEUE_HELD_ROLE`]. Of a role it doesn't have the program only logs an error, and sends:
/// [`first_boot::prepare`] sees to it that the settings have it.
const ROLE: &str = "STALWART_ROLE";

/// Whether the server of this manifest leaves its queue alone.
pub(crate) fn holds_queue(m: &ServerManifest) -> bool {
    m.env.get(ROLE).is_some_and(|r| r == QUEUE_HELD_ROLE)
}

/// The command, environment and volume of one run. The supervisor keeps the [`Run::Serve`] one
/// for restarts, so no recovery password can come back with a crash.
pub(crate) fn manifest(run: &Run, facts: &MailboxFacts, paths: &Paths) -> ServerManifest {
    let mut cmd = vec![
        format!("{}/bin/stalwart", paths.layer),
        "--config".to_string(),
        format!("{}/etc/config.json", paths.layer),
    ];
    let mut env: HashMap<String, String> = [
        ("STALWART_HOSTNAME", facts.hostname.as_str()),
        ("STALWART_SOURCE_URL", facts.source_url.as_str()),
        // Where it would listen if it ever took itself for a new, unconfigured server.
        ("STALWART_RECOVERY_MODE_BIND", "127.0.0.1"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let port = match run {
        Run::Recovery { admin_password } => {
            env.insert("STALWART_RECOVERY_MODE".into(), "1".into());
            // No DNS probe, no web interface fetched: there is no network.
            env.insert("STALWART_RECOVERY_MODE_OFFLINE".into(), "1".into());
            env.insert("STALWART_RECOVERY_MODE_PORT".into(), HTTP_PORT.to_string());
            env.insert("STALWART_RECOVERY_MODE_LOG_LEVEL".into(), "warn".into());
            // Said to be the password itself. Without that, Stalwart goes by how it begins, and one
            // with a `_` in front (1 in 64 of ours) is to it the hash of some other password.
            env.insert(
                "STALWART_RECOVERY_ADMIN".into(),
                format!("{}:{{PLAIN}}{admin_password}", first_boot::RECOVERY_ADMIN),
            );
            HTTP_PORT
        }
        Run::AfterRestore { at } => {
            cmd.push(format!("--after-restore={at}"));
            HTTP_PORT
        }
        Run::Serve => {
            if facts.hold_queue {
                env.insert(ROLE.into(), QUEUE_HELD_ROLE.into());
            }
            IMAP_PORT
        }
    };
    ServerManifest {
        port,
        cmd,
        env,
        working_dir: None,
        health_check: None,
        volumes: vec![VolumeMount {
            name: DATA_VOLUME.to_string(),
            mount: paths.data.clone(),
        }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts() -> MailboxFacts {
        MailboxFacts {
            hostname: "mail.example.com".into(),
            source_url: "https://example.com/source".into(),
            admin_secret: "0123456789abcdef0123456789abcdef".into(),
            restored_at: None,
            hold_queue: false,
        }
    }

    #[test]
    fn only_the_recovery_run_has_an_administrator_and_none_has_the_hosts_secret() {
        let paths = Paths::in_vm(Path::new("/tmp/layers/vdd"));
        assert_eq!(
            paths.layer_seen,
            Path::new("/tmp/layers/vdd/opt/stalwart"),
            "the agent reads the settings below the layer's mountpoint"
        );
        let recovery = Run::Recovery {
            admin_password: "for-this-process".into(),
        };
        for run in [recovery, Run::AfterRestore { at: 7 }, Run::Serve] {
            let m = manifest(&run, &facts(), &paths);
            let text = serde_json::to_string(&m).unwrap();
            let is_recovery = matches!(run, Run::Recovery { .. });
            for key in ["STALWART_RECOVERY_MODE", "STALWART_RECOVERY_ADMIN"] {
                assert_eq!(m.env.contains_key(key), is_recovery, "{run:?} {key}");
            }
            assert_eq!(m.env["STALWART_RECOVERY_MODE_BIND"], "127.0.0.1", "{run:?}");
            assert!(!text.contains(&facts().admin_secret), "{run:?}");
            assert_eq!(
                m.cmd[..3],
                [
                    "/opt/stalwart/bin/stalwart",
                    "--config",
                    "/opt/stalwart/etc/config.json"
                ]
            );
        }
        let restore = manifest(&Run::AfterRestore { at: 7 }, &facts(), &paths);
        assert_eq!(restore.cmd[3..], ["--after-restore=7"]);
    }

    /// `restored_at` stays when the hold is through, so it must not be what holds.
    #[test]
    fn the_queue_is_held_by_its_own_fact_alone() {
        let paths = Paths::in_vm(Path::new("/layer"));
        let mut facts = facts();
        facts.restored_at = Some(7);
        assert!(!holds_queue(&manifest(&Run::Serve, &facts, &paths)));
        facts.hold_queue = true;
        let m = manifest(&Run::Serve, &facts, &paths);
        assert!(holds_queue(&m));
        assert_eq!(m.env["STALWART_ROLE"], "queue-held");
    }

    /// That the real program then takes any is in process_test/lifecycle.rs.
    #[test]
    fn the_recovery_password_is_said_to_be_one_and_not_a_hash() {
        let run = Run::Recovery {
            admin_password: "_begins-as-a-hash-does".into(),
        };
        let m = manifest(&run, &facts(), &Paths::in_vm(Path::new("/layer")));
        assert_eq!(
            m.env["STALWART_RECOVERY_ADMIN"],
            "admin:{PLAIN}_begins-as-a-hash-does"
        );
    }

    #[test]
    fn facts_that_are_absent_broken_or_implausible_are_an_error_without_their_contents() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(MailboxFacts::FILE);
        assert!(load_facts(dir.path()).is_err());
        std::fs::write(&file, serde_json::to_vec(&facts()).unwrap()).unwrap();
        assert_eq!(load_facts(dir.path()).unwrap(), facts());

        // Beside it the held ones count, and only if they hold.
        let held = dir.path().join(MailboxFacts::HELD_FILE);
        std::fs::write(&held, serde_json::to_vec(&facts()).unwrap()).unwrap();
        assert!(load_facts(dir.path()).is_err());
        let mut holds = facts();
        holds.hold_queue = true;
        std::fs::write(&held, serde_json::to_vec(&holds).unwrap()).unwrap();
        assert_eq!(load_facts(dir.path()).unwrap(), holds);
        std::fs::remove_file(&held).unwrap();

        std::fs::write(&file, r#"{"hostname":"a.b","admin_secret":["topsecret"]}"#).unwrap();
        let e = format!("{:#}", load_facts(dir.path()).unwrap_err());
        assert!(!e.contains("topsecret"), "{e}");
        let mut weak = facts();
        weak.admin_secret = "topsecret".into();
        std::fs::write(&file, serde_json::to_vec(&weak).unwrap()).unwrap();
        let e = format!("{:#}", load_facts(dir.path()).unwrap_err());
        assert!(!e.contains("topsecret"), "{e}");
    }
}
