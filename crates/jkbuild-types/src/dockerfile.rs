//! The two-phase Dockerfile contract both sides of the build-VM boundary share
//! (`docs/dockerfile-long-builds-design.md` §4): the `fetch_stage` grammar and the kernel
//! cmdline keys that carry the phase information into the guest.

/// Kernel cmdline key naming the stage built ONLINE (phase 1) in two-phase mode. Absent →
/// single-phase (the whole build runs inside the network window, as before).
pub const FETCH_STAGE_CMDLINE_KEY: &str = "jkbase.fetch_stage";

/// Kernel cmdline key carrying the network window, in whole seconds from the VM's start. The
/// host force-seals at this point whatever the guest does; the guest uses it only to stop a
/// phase 1 that crossed it and fail with a message that names the window. Its clock starts
/// at its own boot, after the host's, so it never fires before the host's seal.
pub const FETCH_DEADLINE_CMDLINE_KEY: &str = "jkbase.fetch_deadline";

/// The longest network window, in seconds, the guest accepts on
/// [`FETCH_DEADLINE_CMDLINE_KEY`] (a day; the host's default is 600 s). The host refuses to
/// boot with a window outside `1..=` this, and the guest fails a build given one: it bounds
/// the deadline arithmetic, and a value past it is a garbled cmdline.
pub const MAX_FETCH_WINDOW_SECS: u64 = 86_400;

/// Longest `fetch_stage` accepted.
pub const MAX_STAGE_NAME_LEN: usize = 64;

/// Whether `name` is a valid `fetch_stage`: `[a-z][a-z0-9_.-]{0,63}`, a Dockerfile stage name
/// as buildah stores it (stage names are matched case-insensitively and kept lower-case).
/// The grammar also makes it a single, metacharacter-free kernel cmdline token.
pub fn is_valid_stage_name(name: &str) -> bool {
    let mut chars = name.chars();
    name.len() <= MAX_STAGE_NAME_LEN
        && chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '.' | '-')
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_names_follow_the_grammar() {
        for ok in ["deps", "d", "fetch-1", "a.b_c-d", &"a".repeat(64)] {
            assert!(is_valid_stage_name(ok), "{ok}");
        }
        for bad in [
            "",
            "Deps",
            "1deps",
            "-deps",
            ".deps",
            "deps stage",
            "deps;rm",
            "deps\n",
            "dëps",
            "deps/x",
            "deps=x",
            &"a".repeat(65),
        ] {
            assert!(!is_valid_stage_name(bad), "{bad:?}");
        }
    }
}
