//! The CDN (docs/cdn-operations.md): off unless a provider key file is given.

use crate::cli::Args;
use crate::secret_file::read_secret;
use jkbase_cdn::Secret;
use jkbase_cdn::bunny::Bunny;
use jkbase_control::cdn::{Cdn, NoFilesAddress, purge_loop};
use jkbase_control::store::{CdnHold, Store};
use jkbase_supervise::spawn_supervised;
use std::sync::Arc;
use std::time::Duration;

/// The CDN if it is configured. One flag without the other, or a key file others can read, fails
/// boot; the provider being down doesn't, as nothing here asks it.
pub(crate) fn prepare(args: &Args, store: &Store) -> anyhow::Result<Option<Arc<Cdn>>> {
    let (file, origin) = match (&args.cdn_key_file, &args.cdn_origin_host) {
        (None, None) => {
            let used = |r: &jkbase_control::store::CdnZoneRow| {
                use jkbase_control::store::CdnZoneState::{Assigned, Retiring};
                matches!(r.state, Assigned(_) | Retiring(_))
            };
            let zones = store.cdn_zones()?;
            let n = zones.iter().filter(|r| used(r)).count();
            if n > 0 {
                tracing::error!(
                    zones = n,
                    "cdn: zones are in use and no --cdn-key-file is given: \
                    nobody watches what they spend, only their caps hold"
                );
            }
            if !zones.is_empty() && matches!(store.cdn_hold()?, CdnHold::Restored { .. }) {
                tracing::error!(
                    "cdn: ALARM: the CDN is held after a restore and no --cdn-key-file is given: \
                    zones that are free by the copy may be in use too (docs/cdn-operations.md)"
                );
            }
            return Ok(None);
        }
        (Some(f), Some(o)) => (f, o.trim().to_ascii_lowercase()),
        _ => anyhow::bail!("--cdn-key-file and --cdn-origin-host must be set together"),
    };
    if !is_hostname(&origin) {
        anyhow::bail!("--cdn-origin-host must be a hostname, without scheme or port");
    }
    let key = read_secret(file, "CDN provider key file")?;
    let provider = Arc::new(Bunny::new(Secret::new(key.expose()))?);
    tracing::info!(%origin, "cdn: configured");
    // Joined up with the files address when that lands (`jkbase_control::cdn::FilesAddress`).
    let files = Arc::new(NoFilesAddress);
    Ok(Some(Arc::new(Cdn::new(
        store.clone(),
        provider,
        files,
        origin,
    ))))
}

fn is_hostname(s: &str) -> bool {
    let label = |l: &str| {
        let ok = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
        (1..=63).contains(&l.len()) && l.bytes().all(ok) && !l.starts_with('-') && !l.ends_with('-')
    };
    s.len() <= 253 && s.contains('.') && s.split('.').all(label)
}

/// Watch the zones and send out purges.
pub(crate) fn spawn(cdn: &Arc<Cdn>, poll_secs: u64) {
    let every = Duration::from_secs(poll_secs);
    let c = cdn.clone();
    spawn_supervised("cdn zones", move || c.clone().run(every));
    let c = cdn.clone();
    spawn_supervised("cdn purges", move || purge_loop(c.clone()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn it_is_off_unless_wholly_configured() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("db.redb")).unwrap();
        let key = dir.path().join("key");
        std::fs::write(&key, "test-key\n").unwrap();
        let mode = |m| std::fs::set_permissions(&key, std::fs::Permissions::from_mode(m)).unwrap();
        mode(0o600);
        let prep = |more: &[&str]| {
            let base = ["jkbase-server", "--fc-dir", "/fc", "--agent-bin", "/agent"];
            let args = Args::try_parse_from(base.iter().chain(more)).unwrap();
            prepare(&args, &store).map(|c| c.is_some())
        };
        let file = ["--cdn-key-file", key.to_str().unwrap()];
        let origin = ["--cdn-origin-host", "origin.example.com"];
        assert!(!prep(&[]).unwrap());
        assert!(prep(&file).is_err());
        assert!(prep(&origin).is_err());
        assert!(prep(&[file, origin].concat()).unwrap());
        assert!(prep(&[file, ["--cdn-origin-host", "https://x"]].concat()).is_err());
        mode(0o640);
        let e = prep(&[file, origin].concat()).unwrap_err();
        assert!(!format!("{e:#}").contains("test-key"));
        mode(0o600);
        std::fs::write(&key, "two\nlines").unwrap();
        assert!(prep(&[file, origin].concat()).is_err());
    }
}
