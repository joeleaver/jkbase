//! `jkbase-server restore-db`: bring a managed database's off-host copy back into this machine's
//! own backup store, by hand, with the server stopped, so that `jkbase db restore` can put it in
//! the project's database once that runs here. Procedure: `docs/restore-control.md`.
//!
//! 1. **Choose** ([`choose`]) the copy from the catalogue, which says whose database it is.
//! 2. **Fetch** it into staging, checked against hashes that lead back to the catalogue
//!    ([`super::restore::fetch`]), and never more than the disk has room for.
//! 3. **Place** ([`place`]) it: a row that says `Pending`, the file under a name nothing has, the
//!    row `Complete`. A run cut off anywhere is finished by the next one.
//!
//! The host never opens what it places: a guest made it, and only that project's guest gets it
//! back. For the same reason nothing here puts it in the database: that takes the engine, which
//! runs only in the guest.
//!
//! A placed backup is kept until it is restored ([`crate::db_retention`]). The control store stays
//! open throughout: its lock is what proves that no server runs, whose boot and nightly loop delete
//! from the same directories.

pub(in crate::offsite) mod choose;
pub(crate) mod cli;
mod place;
#[cfg(test)]
mod tests;
