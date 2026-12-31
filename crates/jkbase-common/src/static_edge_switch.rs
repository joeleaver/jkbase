//! The operator's switch for the static edge (docs/static-edge-cdn-design.md, "Rollout"): who
//! answers static requests, the proxy or the project's VM, changed while the server runs. The
//! control plane stores each change and applies it here; the proxy reads it on every request.
//!
//! It sits above the server's flags, which decide wherever it says nothing. `--static-edge off`
//! turns the edge off altogether, switch included.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError, RwLock};

/// Who answers static requests.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Answers {
    /// The proxy, from the host's copy of the deployment.
    Edge,
    /// The project's VM.
    Vm,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwitchSettings {
    /// The edge does nothing for anyone, whatever the rest says.
    pub stopped: bool,
    /// For every project not named below. `None`: as the server's flags say.
    pub everyone: Option<Answers>,
    pub projects: BTreeMap<String, Answers>,
    /// The edge sends files as they are, and makes no compressed copies. Those there are stay.
    pub uncompressed: bool,
}

/// What the switch says for one project.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rule {
    Stopped,
    Set(Answers),
    /// Nothing: the server's flags decide.
    Flags,
}

/// Cheap to clone (one shared state). Readers never wait on I/O.
#[derive(Clone, Default)]
pub struct StaticEdgeSwitch {
    settings: Arc<RwLock<SwitchSettings>>,
    /// Serializes writers across their store I/O, so two changes can't land out of order.
    writer: Arc<Mutex<()>>,
}

impl StaticEdgeSwitch {
    pub fn rule(&self, project_id: &str) -> Rule {
        let s = (self.settings.read()).unwrap_or_else(PoisonError::into_inner);
        if s.stopped {
            return Rule::Stopped;
        }
        match s.projects.get(project_id).copied().or(s.everyone) {
            Some(answers) => Rule::Set(answers),
            None => Rule::Flags,
        }
    }

    /// Whether the edge sends compressed copies, and has them made.
    pub fn compresses(&self) -> bool {
        let s = (self.settings.read()).unwrap_or_else(PoisonError::into_inner);
        !s.stopped && !s.uncompressed
    }

    /// Make the settings what `change` stored and returns. If it fails nothing changes here, and
    /// its error is returned.
    pub fn sync<E>(
        &self,
        change: impl FnOnce() -> Result<SwitchSettings, E>,
    ) -> Result<SwitchSettings, E> {
        let _writer = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        let new = change()?;
        *(self.settings.write()).unwrap_or_else(PoisonError::into_inner) = new.clone();
        Ok(new)
    }

    /// Drop what is set for `project_id` once `forget` has dropped it from the store.
    pub fn forget<E>(
        &self,
        project_id: &str,
        forget: impl FnOnce() -> Result<(), E>,
    ) -> Result<(), E> {
        let _writer = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        forget()?;
        let mut settings = (self.settings.write()).unwrap_or_else(PoisonError::into_inner);
        settings.projects.remove(project_id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stopped_beats_a_project_which_beats_everyone() {
        let switch = StaticEdgeSwitch::default();
        assert_eq!(switch.rule("a"), Rule::Flags);
        let mut s = SwitchSettings {
            stopped: false,
            everyone: Some(Answers::Edge),
            projects: [("a".to_string(), Answers::Vm)].into(),
            uncompressed: false,
        };
        switch.sync(|| Ok::<_, ()>(s.clone())).unwrap();
        assert_eq!(switch.rule("a"), Rule::Set(Answers::Vm));
        assert_eq!(switch.rule("b"), Rule::Set(Answers::Edge));
        assert!(switch.sync(|| Err(())).is_err());
        assert_eq!(switch.rule("b"), Rule::Set(Answers::Edge), "unchanged");
        assert!(switch.forget("a", || Err(())).is_err());
        assert_eq!(switch.rule("a"), Rule::Set(Answers::Vm), "unchanged");
        switch.forget("a", || Ok::<_, ()>(())).unwrap();
        assert_eq!(switch.rule("a"), Rule::Set(Answers::Edge));
        s.stopped = true;
        switch.sync(|| Ok::<_, ()>(s)).unwrap();
        assert_eq!(switch.rule("b"), Rule::Stopped);
    }
}
