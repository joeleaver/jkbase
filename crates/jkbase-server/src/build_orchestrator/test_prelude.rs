//! The flat namespace the orchestrator's tests are written against: the orchestrator's items
//! and the imports they use unqualified, as when this was one module. Both test trees
//! (`tests`, `onbox`) start from `use super::test_prelude::*`.

pub(super) use super::*;
pub(super) use super::{
    assemble::*, dockerfile::*, lease::*, manifest::*, net::*, progress::*, quota::*, run::*,
    targets::*, toolchain::*, warm_cache::*,
};
pub(super) use anyhow::Result;
pub(super) use jkbase_common::config::{Builder, ProjectConfig};
pub(super) use jkbase_control::api::BuildOptions;
pub(super) use jkbase_control::store::TargetKind;
pub(super) use jkbase_orch::build_image::build_ro_ext4_from_dir;
pub(super) use std::path::{Path, PathBuf};
pub(super) use std::sync::Arc;
pub(super) use std::time::Duration;
