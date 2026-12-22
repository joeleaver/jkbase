//! What is on this machine's disk under a project's id, and whose it is.
//!
//! An id is a name anybody can take once its project is deleted. If one was deleted after the copy
//! was taken and registered again, the copy gives the id back to its old owner, and whatever the
//! new one left here (files, database, git repository, logs) would come with it. So what is under
//! an id stays only if the store being replaced had that id in **the generation the copy has**
//! ([`strangers`]); all else is set aside: kept, under its own path in a directory the server
//! doesn't look at (P0-RSTC-4). That includes what is of projects the copy doesn't have, which the
//! server would delete at its next start.
//!
//! Every change is a rename and [`Placing`] can take each back: until the store itself is
//! replaced, a run that fails leaves the old one with the files it had.

use super::super::restore::install::{contained, remove_tree, sync_dir};
use crate::objectstore_service::is_valid_project_id;
use crate::vm_identity::base_project_id;
use anyhow::{Context, Result, bail, ensure};
use jkbase_objectstore::ObjectStore;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::ErrorKind;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

/// Where things are kept under a project's id, or its database VM's (`<id>.db`), and what follows
/// the id in the name. What `teardown` and `boot_reconcile` remove for a deleted project, but
/// for `builds`, which every start empties.
const PER_PROJECT: &[(&str, &[&str])] = &[
    ("objectstore", &[""]),
    ("hosting", &[""]),
    ("run", &[""]),
    ("snapshots", &[""]),
    ("db-backups", &[""]),
    ("buildcache", &[""]),
    ("diagnostics", &[""]),
    ("logs", &[""]),
    ("git", &[".git"]),
    ("content-images", &[".ext4"]),
    ("data-disks", &[".img", ".holder", ".ext4"]),
];
/// A directory of things set aside, in the data dir: this and when.
const ASIDE: &str = "set-aside-";
/// The index of a store nothing was ever put in is far smaller.
const MAX_EMPTY_INDEX: u64 = 64 * 1024 * 1024;

/// The project something called `name` belongs to, where names end in one of `suffixes`.
fn owner<'a>(name: &'a str, suffixes: &[&str]) -> Option<&'a str> {
    let vm = suffixes.iter().find_map(|s| name.strip_suffix(s))?;
    Some(base_project_id(vm)).filter(|id| is_valid_project_id(id))
}

/// The ids whose files may stay: in the store being replaced and in the copy, and the same project.
pub(super) fn same_projects(
    was: &HashMap<String, Option<String>>,
    copy: &HashMap<String, Option<String>>,
) -> HashSet<String> {
    let same = copy.iter().filter(|(id, g)| {
        // Two rows without a generation say nothing of each other.
        g.is_some() && was.get(*id) == Some(g)
    });
    same.map(|(id, _)| id.clone()).collect()
}

/// Something on the disk that isn't the copy's project's.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Stranger {
    pub(super) project: String,
    /// In the data dir.
    pub(super) path: PathBuf,
}

/// Everything in `data` under an id that isn't in `stays`. An object store with nothing in it is
/// nobody's, and is what a run that crashed leaves; to look, its index is copied to `scratch`.
pub(super) async fn strangers(
    data: &Path,
    stays: &HashSet<String>,
    scratch: &Path,
) -> Result<Vec<Stranger>> {
    let mut out = BTreeSet::new();
    for (sub, suffixes) in PER_PROJECT {
        let dir = data.join(sub);
        let entries = match std::fs::read_dir(&dir) {
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            r => r.with_context(|| dir.display().to_string())?,
        };
        for entry in entries {
            let name = entry?.file_name();
            let Some(id) = name.to_str().and_then(|n| owner(n, suffixes)) else {
                continue;
            };
            if stays.contains(id)
                || (*sub == "objectstore" && is_empty_store(&dir.join(&name), scratch).await?)
            {
                continue;
            }
            out.insert(Stranger {
                project: id.to_string(),
                path: Path::new(sub).join(&name),
            });
        }
    }
    Ok(out.into_iter().collect())
}

/// Whether the object store at `root` has nothing in it: no file but its index, and no bucket or
/// slow-tier copy in that. One that can't be read has something.
async fn is_empty_store(root: &Path, scratch: &Path) -> Result<bool> {
    let index = ObjectStore::index_path(root);
    let Ok(meta) = index.symlink_metadata() else {
        return Ok(false);
    };
    if !meta.is_file() || meta.len() > MAX_EMPTY_INDEX || !only_file(root, &index)? {
        return Ok(false);
    }
    // Looking opens it, which may write.
    let copy = scratch.join("looked-at");
    remove_tree(&copy)?;
    std::fs::create_dir(&copy)?;
    std::fs::copy(&index, ObjectStore::index_path(&copy))?;
    let empty = contained(async move {
        let s = ObjectStore::open(copy)?;
        Ok(s.list_buckets().await?.is_empty() && s.all_remote_ids().await?.is_empty())
    });
    Ok(empty.await.unwrap_or(false))
}

fn only_file(dir: &Path, file: &Path) -> Result<bool> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let fine = if entry.file_type()?.is_dir() {
            only_file(&entry.path(), file)?
        } else {
            entry.path() == file
        };
        if !fine {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Every directory of things set aside, by this run or another.
pub(super) fn set_aside(data: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(data)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with(ASIDE) {
            out.push(entry.path());
        }
    }
    out.sort();
    Ok(out)
}

/// The renames made so far, to take back if the run fails.
#[derive(Debug, Default)]
pub(super) struct Placing {
    done: Vec<(PathBuf, PathBuf)>,
    made: Vec<PathBuf>,
}

impl Placing {
    fn make_dir(&mut self, dir: PathBuf) -> std::io::Result<()> {
        std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
        self.made.push(dir);
        Ok(())
    }

    /// Rename `from` to `to`, where there is nothing.
    pub(super) fn rename(&mut self, from: PathBuf, to: PathBuf) -> Result<()> {
        ensure!(to.symlink_metadata().is_err(), "{} exists", to.display());
        std::fs::rename(&from, &to)
            .with_context(|| format!("moving {} to {}", from.display(), to.display()))?;
        self.done.push((from, to));
        Ok(())
    }

    /// Set `all` aside, under a new directory in `data`.
    pub(super) fn set_aside(&mut self, data: &Path, all: &[Stranger], now: u64) -> Result<()> {
        if all.is_empty() {
            return Ok(());
        }
        let mut n = 0;
        let aside = loop {
            let dir = data.join(format!("{ASIDE}{now}-{n}"));
            match self.make_dir(dir.clone()) {
                Ok(()) => break dir,
                Err(e) if e.kind() == ErrorKind::AlreadyExists && n < 1000 => n += 1,
                Err(e) => return Err(e).with_context(|| dir.display().to_string()),
            }
        };
        for s in all {
            let to = aside.join(&s.path);
            let dir = to.parent().context("no directory")?;
            if !dir.exists() {
                self.make_dir(dir.to_path_buf())?;
            }
            self.rename(data.join(&s.path), to)
                .context("setting another project's files aside")?;
        }
        Ok(())
    }

    /// Make every rename durable.
    pub(super) fn sync(&self) -> Result<()> {
        let mut dirs = BTreeSet::new();
        for p in self.done.iter().flat_map(|(from, to)| [from, to]) {
            dirs.extend(p.parent());
        }
        dirs.extend(self.made.iter().filter_map(|d| d.parent()));
        // A directory taken back is gone, and its parent is in the list.
        dirs.into_iter()
            .filter(|d| d.exists())
            .try_for_each(sync_dir)
    }

    /// Take every rename back, last first.
    pub(super) fn undo(&mut self) -> Result<()> {
        let mut failed = Vec::new();
        for (from, to) in self.done.iter().rev() {
            if let Err(e) = std::fs::rename(to, from) {
                failed.push(format!("{} to {}: {e}", to.display(), from.display()));
            }
        }
        for dir in self.made.iter().rev() {
            // Not empty if something in it couldn't go back.
            let _ = std::fs::remove_dir(dir);
        }
        if !failed.is_empty() {
            bail!("these couldn't be moved back: {}", failed.join("; "));
        }
        self.sync()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whose_a_name_is() {
        for (name, suffixes, want) in [
            ("shop", &[""][..], Some("shop")),
            ("shop.db", &[""], Some("shop")),
            ("shop.git", &[".git"], Some("shop")),
            ("shop.db.img", &[".img", ".holder"], Some("shop")),
            ("shop.holder", &[".img", ".holder"], Some("shop")),
            ("shop", &[".img"], None),
            (".new-host-hold", &[""], None),
            (".index-restore", &[""], None),
            (".cursors.json", &[""], None),
            ("shop.holder.tmp.12", &[".img", ".holder"], None),
            ("", &[""], None),
        ] {
            assert_eq!(owner(name, suffixes), want, "{name}");
        }
    }

    #[test]
    fn a_project_is_the_same_only_in_the_same_generation() {
        let of = |all: &[(&str, Option<&str>)]| -> HashMap<String, Option<String>> {
            let all = all.iter();
            all.map(|(id, g)| (id.to_string(), g.map(str::to_string)))
                .collect()
        };
        let was = of(&[("a", Some("1")), ("b", Some("1")), ("c", None), ("d", None)]);
        let copy = of(&[
            ("a", Some("1")),
            ("b", Some("2")),
            ("c", None),
            ("d", Some("1")),
            ("e", Some("1")),
        ]);
        let same = same_projects(&was, &copy);
        assert_eq!(same, HashSet::from(["a".to_string()]));
    }

    #[test]
    fn what_is_undone_is_as_it_was_and_nothing_is_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let at = |p: &str| dir.path().join(p);
        for d in ["hosting/a", "git/a.git"] {
            std::fs::create_dir_all(at(d)).unwrap();
        }
        std::fs::write(at("hosting/a/f"), b"1").unwrap();
        let all = ["hosting/a", "git/a.git", "logs/gone"].map(|p| Stranger {
            project: "a".into(),
            path: p.into(),
        });
        let mut p = Placing::default();
        p.set_aside(dir.path(), &all, 5).unwrap_err();
        assert!(at("set-aside-5-0/hosting/a/f").exists() && !at("hosting/a").exists());
        p.undo().unwrap();
        assert_eq!(std::fs::read(at("hosting/a/f")).unwrap(), b"1");
        assert!(at("git/a.git").exists());
        assert_eq!(set_aside(dir.path()).unwrap(), [] as [PathBuf; 0]);

        std::fs::create_dir(at("set-aside-5-0")).unwrap();
        let mut p = Placing::default();
        p.set_aside(dir.path(), &all[..2], 5).unwrap();
        assert!(at("set-aside-5-1/git/a.git").exists());
        p.rename(at("set-aside-5-1/git/a.git"), at("hosting"))
            .unwrap_err();
    }
}
