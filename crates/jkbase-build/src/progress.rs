//! Build-record progress, persisted to the same redb the API reads.

use super::targets::TargetSpec;
use super::{BuildDeps, now};
use jkbase_control::store::{BuildPhase, BuildTargetStatus, Store};
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::warn;

/// Combined build-log tail kept in the build record (per-target logs concatenated).
pub(super) const LOG_TAIL_CAP: usize = 64 * 1024;

/// Seed the record's per-target rows (all queued) and the VM timeout its targets run under.
pub(super) fn seed_targets(
    store: &Store,
    project_id: &str,
    build_id: u64,
    specs: &[TargetSpec],
    vm_timeout: Duration,
) {
    if let Ok(Some(mut r)) = store.get_build(project_id, build_id) {
        r.build_timeout_secs = Some(u32::try_from(vm_timeout.as_secs()).unwrap_or(u32::MAX));
        r.targets = specs
            .iter()
            .map(|s| BuildTargetStatus {
                name: s.name.clone(),
                kind: s.kind,
                phase: BuildPhase::Queued,
                detail: None,
                cache_hit: false,
                started_at: None,
                finished_at: None,
                builder_digest: None,
                cache_key: None,
                source_commit: None,
                duration_breakdown_ms: Default::default(),
            })
            .collect();
        r.updated_at = now();
        if let Err(e) = store.save_build(&r) {
            warn!(project_id, build_id, error = %e, "failed to seed build targets");
        }
    }
}

/// Tell the tenant `note` once the build has succeeded.
pub(super) fn add_note(store: &Store, project_id: &str, build_id: u64, note: String) {
    if let Ok(Some(mut r)) = store.get_build(project_id, build_id) {
        r.notes.push(note);
        r.updated_at = now();
        if let Err(e) = store.save_build(&r) {
            warn!(project_id, build_id, error = %e, "failed to add a note to the build");
        }
    }
}

#[allow(clippy::too_many_arguments)] // one record mutation: identity + change + log
pub(super) async fn update_target(
    deps: &BuildDeps,
    record_lock: &Mutex<()>,
    project_id: &str,
    build_id: u64,
    name: &str,
    phase: BuildPhase,
    mutate: impl FnOnce(&mut BuildTargetStatus),
    append_log: Option<&[u8]>,
) {
    let _g = record_lock.lock().await;
    if let Ok(Some(mut r)) = deps.store.get_build(project_id, build_id) {
        if let Some(t) = r.targets.iter_mut().find(|t| t.name == name) {
            t.phase = phase;
            mutate(t);
        }
        if let Some(log) = append_log {
            append_log_tail(&mut r.log_tail, name, log);
        }
        r.updated_at = now();
        if let Err(e) = deps.store.save_build(&r) {
            warn!(project_id, build_id, target = %name, error = %e, "failed to persist build progress");
        }
    }
}

/// Append a target's log slice to the combined tail, keeping the last
/// [`LOG_TAIL_CAP`] bytes so a chatty build can't grow the record unbounded.
pub(super) fn append_log_tail(tail: &mut String, name: &str, log: &[u8]) {
    if log.is_empty() {
        return;
    }
    tail.push_str(&format!("\n===== {name} =====\n"));
    tail.push_str(&String::from_utf8_lossy(log));
    if tail.len() > LOG_TAIL_CAP {
        // Keep the tail; trim on a char boundary.
        let cut = tail.len() - LOG_TAIL_CAP;
        let mut idx = cut;
        while idx < tail.len() && !tail.is_char_boundary(idx) {
            idx += 1;
        }
        *tail = tail.split_off(idx);
    }
}
