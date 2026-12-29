//! `restore-disk` with this machine's VMs: the command is [`jkbase_offsite::restore_disk`]'s, who has a disk
//! here is [`holders`]' to tell.

mod holders;
#[cfg(test)]
mod onbox;
#[cfg(test)]
mod onbox_replace;

use holders::Machine;
use jkbase_offsite::restore_disk::cli;

/// The command, from the process's arguments to its exit code.
pub(crate) async fn run() -> i32 {
    cli::run(|data| Box::new(Machine::new(data))).await
}
