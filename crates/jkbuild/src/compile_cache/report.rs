//! What the tenant's build log says about the compile cache. On a live host the build log is
//! the only record of which path a build took (the VM's console is deleted with the jail), so
//! every outcome — warm, cold and why, retried, saved or not — lands there in one line each.

/// Why a compile ran without an earlier build's `target/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cold {
    /// A new image, or one whose earlier build left nothing to reuse.
    NoEarlierBuild,
    /// The stamp (rustc, targets, cargo config, vendored sources) differs from the one recorded.
    ToolchainChanged,
    /// Marked cold-only: an earlier warm build failed where its cold retry built.
    ColdOnly,
    /// The room guarantee cleared it.
    ShortOfRoom,
    /// This build's warm compile failed; the cache was cleared for the cold retry.
    Retry,
}

impl Cold {
    fn why(self) -> &'static str {
        match self {
            Cold::NoEarlierBuild => "no earlier build to reuse",
            Cold::ToolchainChanged => "the Rust toolchain, targets or cargo config changed",
            Cold::ColdOnly => {
                "this app builds cold (an earlier warm build failed where a cold one built)"
            }
            Cold::ShortOfRoom => "the cache was short of room",
            Cold::Retry => "retrying after the warm compile failed",
        }
    }
}

/// The build-log line for a bound cache: warm, or cold and why.
pub fn bound(warm: bool, cold: Option<Cold>) -> String {
    if warm {
        "jkbuild: compile cache: warm (reusing target/ from an earlier build)\n".to_string()
    } else {
        let why = cold.unwrap_or(Cold::NoEarlierBuild).why();
        format!("jkbuild: compile cache: cold ({why})\n")
    }
}

/// Append `msg` to the tenant's build log (and the console). Best effort: a build log that
/// can't be written never fails the build.
pub fn log(msg: &str) {
    let _ = crate::lifecycle::append_log(msg);
}
