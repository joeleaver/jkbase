//! The control store's list of needs at start (docs/start-check.md): the file the check before each
//! start reads is written again, and a store this build can't look after is refused.

use anyhow::{Context, Result, bail};
use clap::Parser;
use jkbase_common::needs::{Need, SERVER, SERVER_CAPABILITIES};
use jkbase_control::store::{NEEDS_FILE, Store, StoreNeed, write_needs_file_offline};
use std::path::{Path, PathBuf};

/// Right after the store opens, before anything answers or deletes. The check has normally judged
/// already; this covers a store that came without its file, as after `restore-control`.
pub(crate) fn enforce(store: &Store, data_dir: &Path) -> Result<()> {
    let file = data_dir.join(NEEDS_FILE);
    if let Err(e) = store.write_needs_file(&file) {
        // No needs, nothing to protect: not worth a refused start. (An unreadable list errors here.)
        if !store.needs()?.is_empty() {
            return Err(e);
        }
        tracing::warn!("the empty list of needs could not be written: {e:#}");
    }
    let missing = unmet(&store.needs()?, SERVER_CAPABILITIES);
    if !missing.is_empty() {
        bail!(
            "this data needs a server that can do {}, and this build can't: it would lose data. \
             Start a newer build (docs/start-check.md)",
            missing.join(", ")
        );
    }
    Ok(())
}

/// The needs that bind the server and that `can` doesn't cover.
fn unmet(needs: &[StoreNeed], can: &[Need]) -> Vec<String> {
    needs
        .iter()
        .filter(|n| n.services.iter().any(|s| s == SERVER))
        .filter(|n| !can.iter().any(|c| c.name == n.name))
        .map(|n| n.name.clone())
        .collect()
}

/// Write the list of needs again from the control store, with the server stopped.
#[derive(Parser)]
#[command(name = "jkbase-server write-needs")]
struct Args {
    #[arg(long, default_value = "/var/jkbase")]
    data_dir: PathBuf,
}

pub(crate) fn write_needs() -> Result<()> {
    let args = Args::parse_from(std::env::args_os().skip(1));
    let file = args.data_dir.join(NEEDS_FILE);
    let needs = write_needs_file_offline(&args.data_dir.join("jkbase.redb"), &file)
        .context("the list of needs was not written")?;
    println!("{}: {} need(s)", file.display(), needs.len());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use jkbase_common::needs::{EDGE, MAILBOXES};

    fn store(dir: &Path) -> Store {
        Store::open(&dir.join("jkbase.redb")).unwrap()
    }

    #[test]
    fn a_start_writes_the_file_and_refuses_what_it_cannot_do() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let file = dir.path().join(NEEDS_FILE);
        enforce(&store, dir.path()).unwrap();
        assert!(file.exists());

        // The edge's needs are not the server's.
        let edge_only = Need {
            name: "x",
            services: &[EDGE],
        };
        store.add_need(&file, &edge_only, 1).unwrap();
        enforce(&store, dir.path()).unwrap();

        let unknown = Need {
            name: "from-the-future",
            services: &[SERVER],
        };
        store.add_need(&file, &unknown, 1).unwrap();
        std::fs::remove_file(&file).unwrap();
        let said = enforce(&store, dir.path()).unwrap_err().to_string();
        assert!(said.contains("from-the-future"), "{said}");
        assert!(
            file.exists(),
            "written even so: the check then refuses the next start"
        );
    }

    #[test]
    fn a_need_is_met_by_its_name() {
        let need = StoreNeed {
            name: MAILBOXES.name.into(),
            services: vec![SERVER.into(), EDGE.into()],
            added_unix: 0,
        };
        assert_eq!(unmet(std::slice::from_ref(&need), &[]), ["mailboxes"]);
        assert!(unmet(&[need], &[MAILBOXES]).is_empty());
    }

    #[test]
    fn an_unwritable_file_stops_only_a_store_with_needs() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let gone = dir.path().join("gone");
        enforce(&store, &gone).unwrap();
        let need = Need {
            name: "x",
            services: &[EDGE],
        };
        store
            .add_need(&dir.path().join(NEEDS_FILE), &need, 1)
            .unwrap();
        assert!(enforce(&store, &gone).is_err());
    }
}
