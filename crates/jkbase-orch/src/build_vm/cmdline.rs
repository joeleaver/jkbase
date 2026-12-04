//! Values the host puts on the build VM's kernel cmdline, each checked to stay one token the
//! guest reads as meant: a refused value refuses the boot, or is refused at deploy, rather
//! than being dropped and silently building something else.

use anyhow::{Result, bail};
use jkbuild_types::dockerfile::{
    FETCH_DEADLINE_CMDLINE_KEY, FETCH_STAGE_CMDLINE_KEY, MAX_FETCH_WINDOW_SECS, is_valid_stage_name,
};
use std::time::Duration;

/// The two-phase Dockerfile cmdline tokens (design §4.1, §4.3): the fetch stage, and the
/// network window (`window`, when the host will seal) the guest bounds that stage by. An
/// invalid stage refuses the boot: dropping the token would silently build the whole
/// Dockerfile inside the window instead. So does a window the guest would refuse (outside
/// `1..=`[`MAX_FETCH_WINDOW_SECS`] seconds): the guest would fail the build only after boot.
/// A fractional window is rounded up, so the guest's end never falls before the host's seal.
pub(super) fn phase_args(fetch_stage: Option<&str>, window: Option<Duration>) -> Result<String> {
    let mut args = String::new();
    if let Some(stage) = fetch_stage {
        if !is_valid_stage_name(stage) {
            bail!("fetch_stage {stage:?} is not a valid Dockerfile stage name");
        }
        args.push_str(&format!(" {FETCH_STAGE_CMDLINE_KEY}={stage}"));
    }
    if let Some(window) = window {
        let secs = window.as_secs() + u64::from(window.subsec_nanos() > 0);
        if !(1..=MAX_FETCH_WINDOW_SECS).contains(&secs) {
            bail!(
                "the build's network window ({window:?}) is outside the 1..={MAX_FETCH_WINDOW_SECS} \
                 seconds the build VM accepts"
            );
        }
        args.push_str(&format!(" {FETCH_DEADLINE_CMDLINE_KEY}={secs}"));
    }
    Ok(args)
}

/// A path is safe to land verbatim on the kernel cmdline (as `jkbase.dockerfile=`
/// or `jkbase.build_subdir=`) iff it is a single token of path-y characters only:
/// alphanumerics plus `._-/`, non-empty, no leading `/` or `-`, and no `..`
/// traversal. Anything else (spaces, quotes, shell metacharacters) is rejected so it
/// cannot inject extra cmdline tokens. Shared so the orchestrator can reject such a
/// path at deploy time (`validate_manifest`) rather than silently dropping the token
/// here and building at the wrong dir — the two checks must use the same predicate.
pub fn is_safe_cmdline_path(p: &str) -> bool {
    !p.is_empty()
        && !p.starts_with('/')
        && !p.starts_with('-')
        && !p.contains("..")
        && p.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_cmdline_path_accepts_paths_rejects_injection() {
        assert!(is_safe_cmdline_path("Dockerfile"));
        assert!(is_safe_cmdline_path("docker/Dockerfile"));
        assert!(is_safe_cmdline_path("svc/api.Dockerfile"));
        assert!(!is_safe_cmdline_path("")); // empty
        assert!(!is_safe_cmdline_path("/etc/passwd")); // absolute
        assert!(!is_safe_cmdline_path("../escape/Dockerfile")); // traversal
        assert!(!is_safe_cmdline_path("a b/Dockerfile")); // space => extra token
        assert!(!is_safe_cmdline_path("Dockerfile;rm -rf")); // shell meta
        assert!(!is_safe_cmdline_path("-rf")); // leading dash => flag
    }

    #[test]
    fn phase_args_carry_the_stage_and_window_or_refuse_the_boot() {
        let window = Some(Duration::from_secs(600));
        assert_eq!(phase_args(None, None).unwrap(), "", "single-phase, offline");
        assert_eq!(
            phase_args(None, window).unwrap(),
            " jkbase.fetch_deadline=600"
        );
        assert_eq!(
            phase_args(Some("deps"), window).unwrap(),
            " jkbase.fetch_stage=deps jkbase.fetch_deadline=600"
        );
        for bad in ["", "Deps", "deps x", "deps jkbase.proxy=http://evil", "-x"] {
            assert!(phase_args(Some(bad), window).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_window_the_guest_would_refuse_refuses_the_boot() {
        let secs = |s: f64| phase_args(None, Some(Duration::from_secs_f64(s)));
        assert_eq!(secs(1.0).unwrap(), " jkbase.fetch_deadline=1");
        assert_eq!(secs(86_400.0).unwrap(), " jkbase.fetch_deadline=86400");
        // Rounded up, never down: the guest's end must not precede the host's seal.
        assert_eq!(secs(0.2).unwrap(), " jkbase.fetch_deadline=1");
        assert_eq!(secs(599.5).unwrap(), " jkbase.fetch_deadline=600");
        for bad in [0.0, 86_400.5, 86_401.0, 1e9] {
            let err = secs(bad).unwrap_err().to_string();
            assert!(err.contains("1..=86400"), "{bad}: {err}");
        }
    }
}
