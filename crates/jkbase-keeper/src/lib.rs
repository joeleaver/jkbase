//! `jkbase-keeper` — looks after jkbase's off-host backups. The server can only add copies;
//! this program, run once a day under its own user and keys, is the only one that extends
//! their locks, checks them and deletes them, so a mistake here loses backups for good.
//! Design: docs/cold-storage-tier-design.md, "The life of a copy"; operator: docs/keeper.md.

pub mod checker;
