//! On-box: what a built app does in a runtime VM, where the server's own parts are under test too.
//! The builds, and the tests that need nothing of the server, are in `jkbase_build::onbox`.

use jkbase_build::onbox::*;
use jkbase_control::store::Store;
use std::path::PathBuf;
use std::time::Duration;

mod mail_submission;
mod managed_db_dedicated;
mod managed_db_reach;
mod readoption;
mod snapshots;
