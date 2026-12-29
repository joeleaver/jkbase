//! Which files hold the version a download is of, and what keeps them there. That is a path and a
//! pin for every part, thousands for a large upload, so all downloads of one version share it, and
//! what the versions being sent take together is limited, per project and in all.

use super::slots::share;
use std::any::Any;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

/// About what a version takes besides its paths, and each of its parts besides its own: the list's
/// and the pins' entries.
const EACH: usize = 128;

#[derive(Default)]
struct State {
    held: usize,
    /// A project is present only while a version of its is.
    projects: HashMap<Arc<str>, Held>,
}

#[derive(Default)]
struct Held {
    bytes: usize,
    /// The latest version found of each (bucket, key).
    latest: HashMap<(String, String), Weak<Version>>,
}

pub(super) struct Versions {
    per_project: usize,
    total: usize,
    state: Mutex<State>,
}

pub(super) struct Version {
    /// The files that hold it, in order, and how long each is.
    pub(super) parts: Vec<(PathBuf, u64)>,
    _pin: Box<dyn Any + Send + Sync>,
    bytes: usize,
    project: Arc<str>,
    name: (String, String),
    all: Arc<Versions>,
}

impl Versions {
    pub(super) fn new(per_project: usize, total: usize) -> Self {
        Self {
            per_project,
            total,
            state: Mutex::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The version in `parts`, the one other downloads have if it is the same; `None`: no memory
    /// for another now.
    pub(super) fn hold(
        self: &Arc<Self>,
        project: &Arc<str>,
        bucket: &str,
        key: &str,
        parts: Vec<(PathBuf, u64)>,
        pin: Box<dyn Any + Send + Sync>,
    ) -> Option<Arc<Version>> {
        let name = (bucket.to_string(), key.to_string());
        // Not to be dropped under the lock, which its drop takes.
        let other;
        let mut state = self.lock();
        let its = state.projects.get(project);
        other = its.and_then(|its| its.latest.get(&name)?.upgrade());
        if let Some(same) = other.as_ref().filter(|v| v.parts == parts) {
            return Some(same.clone());
        }
        // The pins name each part once more.
        let paths = parts
            .iter()
            .map(|(path, _)| 2 * path.as_os_str().len() + EACH);
        let bytes = paths.sum::<usize>() + EACH;
        let held = its.map_or(0, |its| its.bytes);
        if held + bytes > share(self.per_project, state.held, self.total) {
            return None;
        }
        state.held += bytes;
        let its = state.projects.entry(project.clone()).or_default();
        its.bytes += bytes;
        let version = Arc::new(Version {
            parts,
            _pin: pin,
            bytes,
            project: project.clone(),
            name: name.clone(),
            all: self.clone(),
        });
        its.latest.insert(name, Arc::downgrade(&version));
        Some(version)
    }
}

impl Drop for Version {
    fn drop(&mut self) {
        let mut state = self.all.lock();
        state.held -= self.bytes;
        let Some(its) = state.projects.get_mut(&self.project) else {
            return;
        };
        its.bytes -= self.bytes;
        // A newer one may be there by now.
        if (its.latest.get(&self.name)).is_some_and(|v| v.strong_count() == 0) {
            its.latest.remove(&self.name);
        }
        if its.bytes == 0 {
            state.projects.remove(&self.project);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downloads_of_one_version_share_it_and_others_are_limited() {
        let all = Arc::new(Versions::new(10_000, 1_000_000));
        let app: Arc<str> = "app".into();
        let hold = |key: &str, id: &str| {
            let parts = (0..30).map(|n| (PathBuf::from(format!("{id}{n}")), 1));
            all.hold(&app, "b", key, parts.collect(), Box::new(()))
        };
        let first = hold("k", "a").unwrap();
        let more: Vec<_> = (0..100).map(|_| hold("k", "a").unwrap()).collect();
        assert!(more.iter().all(|v| Arc::ptr_eq(v, &first)));
        let newer = hold("k", "b").unwrap();
        assert!(!Arc::ptr_eq(&newer, &first));
        assert!(hold("other", "c").is_none(), "no memory for a third");
        drop((first, more));
        assert!(Arc::ptr_eq(&hold("k", "b").unwrap(), &newer));
        assert!(hold("other", "c").is_some());
        drop(newer);
        let state = all.lock();
        assert!(state.held == 0 && state.projects.is_empty());
    }
}
