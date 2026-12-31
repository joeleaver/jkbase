//! The static edge's switch as stored ([`jkbase_common::static_edge_switch`]), so a restart keeps
//! what the operator set: one row per project named, and one for everything else.
//!
//! The rows are in [`MAIL_GLOBAL`], which every build has and reads by key only: with a table of their
//! own, the server before this one would stop copying its store off the host after a rollback.

use super::*;
use jkbase_common::static_edge_switch::{Answers, SwitchSettings};

const EVERYONE: &str = "static_edge:everyone";
/// Then the project's id.
const PROJECT: &str = "static_edge:project:";

#[derive(Default, Serialize, Deserialize)]
struct Everyone {
    stopped: bool,
    answers: Option<Answers>,
    /// A server that doesn't know it drops it at its next change: compression is on again then.
    #[serde(default)]
    uncompressed: bool,
}

#[derive(Serialize, Deserialize)]
struct Named {
    answers: Answers,
    /// The project's when it was set. A server that doesn't know these rows leaves them behind when
    /// it deletes a project; they say nothing about the id's next owner.
    generation: String,
}

/// A change to the switch. What it leaves out stays as it is.
#[derive(Debug, Default)]
pub struct SwitchChange {
    pub stopped: Option<bool>,
    /// `Some(None)`: back to the server's flags.
    pub everyone: Option<Option<Answers>>,
    pub uncompressed: Option<bool>,
    /// `None` for a project: it goes with everyone again.
    pub projects: Vec<(String, Option<Answers>)>,
}

/// Why [`Store::change_static_edge`] refused: no such project. Nothing was written.
#[derive(Debug)]
pub struct NoSuchProject(pub String);

impl std::fmt::Display for NoSuchProject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "project '{}' not found", self.0)
    }
}

impl std::error::Error for NoSuchProject {}

impl Store {
    pub fn static_edge_settings(&self) -> Result<SwitchSettings> {
        let txn = self.db.begin_read()?;
        read_settings(&txn.open_table(MAIL_GLOBAL)?, &txn.open_table(PROJECTS)?)
    }

    /// Apply `change`, all of it or nothing, and return the settings it leaves.
    pub fn change_static_edge(&self, change: &SwitchChange) -> Result<SwitchSettings> {
        // Read ahead: the first reading of an old project's generation writes it.
        let mut generations = std::collections::BTreeMap::new();
        for (id, _) in &change.projects {
            let Some(generation) = self.project_generation(id)? else {
                return Err(NoSuchProject(id.clone()).into());
            };
            generations.insert(id.as_str(), generation);
        }
        let txn = self.db.begin_write()?;
        let settings = {
            let projects = txn.open_table(PROJECTS)?;
            let mut table = txn.open_table(MAIL_GLOBAL)?;
            for (id, answers) in &change.projects {
                let generation = &generations[id.as_str()];
                // Deleted since: a row can't outlive its project.
                if generation_of(&projects, id)?.as_ref() != Some(generation) {
                    return Err(NoSuchProject(id.clone()).into());
                }
                let key = format!("{PROJECT}{id}");
                match *answers {
                    Some(answers) => {
                        let generation = generation.clone();
                        let row = serde_json::to_vec(&Named {
                            answers,
                            generation,
                        })?;
                        table.insert(key.as_str(), row.as_slice())?;
                    }
                    None => {
                        table.remove(key.as_str())?;
                    }
                }
            }
            let mut everyone = read_everyone(&table)?;
            everyone.stopped = change.stopped.unwrap_or(everyone.stopped);
            everyone.answers = change.everyone.unwrap_or(everyone.answers);
            everyone.uncompressed = change.uncompressed.unwrap_or(everyone.uncompressed);
            table.insert(EVERYONE, serde_json::to_vec(&everyone)?.as_slice())?;
            read_settings(&table, &projects)?
        };
        txn.commit()?;
        Ok(settings)
    }

    /// Drop what is set for one project. Reads no other row, so a damaged one can't stop a delete.
    pub fn forget_static_edge(&self, project_id: &str) -> Result<()> {
        let txn = self.db.begin_write()?;
        txn.open_table(MAIL_GLOBAL)?
            .remove(format!("{PROJECT}{project_id}").as_str())?;
        txn.commit()?;
        Ok(())
    }
}

fn generation_of(
    projects: &impl ReadableTable<&'static str, &'static [u8]>,
    id: &str,
) -> Result<Option<String>> {
    Ok(match projects.get(id)? {
        Some(row) => serde_json::from_slice::<Project>(row.value())?.generation,
        None => None,
    })
}

/// Unreadable counts as stopped, which the next change to it replaces.
fn read_everyone(table: &impl ReadableTable<&'static str, &'static [u8]>) -> Result<Everyone> {
    let Some(row) = table.get(EVERYONE)? else {
        return Ok(Everyone::default());
    };
    Ok(serde_json::from_slice(row.value()).unwrap_or_else(|e| {
        tracing::error!(error = %e, "the static edge's switch is unreadable; the edge is stopped");
        Everyone {
            stopped: true,
            ..Everyone::default()
        }
    }))
}

fn read_settings(
    table: &impl ReadableTable<&'static str, &'static [u8]>,
    projects: &impl ReadableTable<&'static str, &'static [u8]>,
) -> Result<SwitchSettings> {
    let everyone = read_everyone(table)?;
    let mut named = std::collections::BTreeMap::new();
    for row in table.range(PROJECT..)? {
        let (key, row) = row?;
        let Some(id) = key.value().strip_prefix(PROJECT) else {
            break;
        };
        // One damaged row mustn't keep the operator from stopping the edge: its project goes to
        // the VM, which is always a correct answer.
        let set = serde_json::from_slice::<Named>(row.value()).map_err(anyhow::Error::from);
        match set.and_then(|set| Ok((generation_of(projects, id)?, set))) {
            Ok((now, set)) if now.as_ref() == Some(&set.generation) => {
                named.insert(id.to_string(), set.answers);
            }
            Ok(_) => {}
            Err(e) => {
                tracing::error!(project_id = id, error = %e, "static edge setting unreadable; the VM answers");
                named.insert(id.to_string(), Answers::Vm);
            }
        }
    }
    Ok(SwitchSettings {
        stopped: everyone.stopped,
        everyone: everyone.answers,
        projects: named,
        uncompressed: everyone.uncompressed,
    })
}
