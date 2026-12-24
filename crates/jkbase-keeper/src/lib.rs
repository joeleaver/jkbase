//! `jkbase-keeper` — looks after jkbase's off-host backups. The server can only add copies;
//! this program, run once a day under its own user and keys, is the only one that extends
//! their locks, checks them and deletes them, so a mistake here loses backups for good.
//! Design: docs/cold-storage-tier-design.md, "The life of a copy"; operator: docs/keeper.md.
//!
//! - [`scan`] reads the buckets into a [`view`]; what couldn't be read is a gap in it.
//! - [`rules`] decides, from that, the verdicts and the time alone, what is kept, extended and
//!   deleted. Pure; everything that matters is tested there.
//! - [`act`] carries it out, no more than [`tell`] has put in a report first. [`checks`] reads
//!   copies back ([`due`] and [`losses`] say which, [`line`] in what order) and has a
//!   [`checker::Checker`] ([`vm`]) open them; its answers are [`notes`], the next run's verdicts.
//!   [`reread`] says which parts are read back again before their year is over.
//! - [`run`] puts a day together and writes the reports ([`alerts`], [`growth`], [`outbox`]).

pub mod act;
pub mod alerts;
pub mod checker;
pub mod checks;
pub mod clock;
pub mod config;
pub mod disk;
pub mod due;
pub mod growth;
pub mod keys;
pub mod line;
pub mod losses;
pub mod notes;
pub mod outbox;
pub mod reread;
pub mod rules;
pub mod run;
pub mod scan;
mod steps;
pub mod tell;
pub mod view;
pub mod vm;

#[cfg(test)]
mod fake_s3;
#[cfg(test)]
mod sim;
