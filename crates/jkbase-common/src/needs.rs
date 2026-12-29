//! What a build must be able to do before it may start on this machine's data
//! (docs/managed-mailboxes-design.md §3.1, docs/start-check.md).
//!
//! Some data is lost, not just unused, under a build from before the feature that wrote it. So the
//! control store lists its **needs**, each a name and the services it binds, and mirrors them in a
//! plain file; a build prints what it can do (`--capabilities`); and `tools/start-check.sh`, which
//! lives on the machine and not in the release, compares the two before every start.
//!
//! Both texts have a first line naming the format and a last line `end <count>`: a cut-off or
//! foreign text never passes for a short list.

use std::fmt::Write as _;

/// The services a need can bind, by the names the file and the check use.
pub const SERVER: &str = "server";
pub const EDGE: &str = "edge";

/// Something a build must be able to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Need {
    pub name: &'static str,
    pub services: &'static [&'static str],
}

/// Mailboxes that may get a `250`. A build without them answers `550` and drops held mail.
pub const MAILBOXES: Need = Need {
    name: "mailboxes",
    services: &[SERVER, EDGE],
};
/// Mail as the platform's own domain (§9): a build without it takes the domain's records out of DNS.
pub const PLATFORM_MAIL_DOMAIN: Need = Need {
    name: "platform-mail-domain",
    services: &[SERVER],
};

/// What this `jkbase-server` can do. A name is added by the PR that makes the thing *work*, not by
/// the one that adds its table.
pub const SERVER_CAPABILITIES: &[Need] = &[MAILBOXES, PLATFORM_MAIL_DOMAIN];
/// What this `jkbase-mail` can do.
pub const EDGE_CAPABILITIES: &[Need] = &[MAILBOXES];

/// Where the edge that runs says the same, on its loopback listener. The file in its place may be
/// another build already.
pub const PATH_CAPABILITIES: &str = "/capabilities";

const CAPABILITIES_HEADER: &str = "jkbase-capabilities v1";
pub const NEEDS_HEADER: &str = "jkbase-needs v1";

/// A name the check can read: lowercase letters, digits and `-`, not first, at most 64.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// What `--capabilities` prints.
pub fn capabilities_text(can: &[Need]) -> String {
    let mut out = format!("{CAPABILITIES_HEADER}\n");
    for n in can {
        let _ = writeln!(out, "{}", n.name);
    }
    let _ = writeln!(out, "end {}", can.len());
    out
}

/// Whether what `--capabilities` printed names `need`; `None` if it isn't whole.
pub fn can_do(text: &str, need: &Need) -> Option<bool> {
    let lines: Vec<&str> = text.strip_suffix('\n')?.split('\n').collect();
    let [CAPABILITIES_HEADER, names @ .., end] = lines.as_slice() else {
        return None;
    };
    let whole = *end == format!("end {}", names.len()) && names.iter().all(|n| valid_name(n));
    whole.then(|| names.contains(&need.name))
}

/// The needs file: one line per need, `<name> <service>[,<service>…]`.
pub fn needs_text<'a>(needs: impl IntoIterator<Item = (&'a str, &'a [String])>) -> String {
    let mut out = format!("{NEEDS_HEADER}\n");
    let mut n = 0;
    for (name, services) in needs {
        let _ = writeln!(out, "{name} {}", services.join(","));
        n += 1;
    }
    let _ = writeln!(out, "end {n}");
    out
}

/// Answer `<binary> --capabilities`: `true` if that was asked, and the caller exits. Call it first
/// in `main`: the check runs this as root, outside the service's sandbox, so nothing else may
/// happen before it.
pub fn answered_capabilities(can: &[Need]) -> bool {
    let asked = std::env::args_os()
        .nth(1)
        .is_some_and(|a| a == "--capabilities");
    if asked {
        print!("{}", capabilities_text(can));
    }
    asked
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texts_are_what_the_check_reads() {
        assert_eq!(capabilities_text(&[]), "jkbase-capabilities v1\nend 0\n");
        assert_eq!(
            capabilities_text(&[MAILBOXES, PLATFORM_MAIL_DOMAIN]),
            "jkbase-capabilities v1\nmailboxes\nplatform-mail-domain\nend 2\n"
        );
        assert_eq!(needs_text([]), "jkbase-needs v1\nend 0\n");
        let both = [SERVER.to_string(), EDGE.to_string()];
        assert_eq!(
            needs_text([("mailboxes", &both[..]), ("x", &both[..1])]),
            "jkbase-needs v1\nmailboxes server,edge\nx server\nend 2\n"
        );
    }

    #[test]
    fn only_a_whole_answer_says_what_a_build_can_do() {
        let both = capabilities_text(&[PLATFORM_MAIL_DOMAIN, MAILBOXES]);
        assert_eq!(can_do(&both, &MAILBOXES), Some(true));
        assert_eq!(can_do(&capabilities_text(&[]), &MAILBOXES), Some(false));
        let other = "jkbase-capabilities v1\nmailboxes-2\nend 1\n";
        assert_eq!(can_do(other, &MAILBOXES), Some(false));
        for bad in [
            "",
            "ok",
            "mailboxes\n",
            "jkbase-capabilities v1\nmailboxes\n",
            "jkbase-capabilities v1\nmailboxes\nend 1",
            "jkbase-capabilities v1\nmailboxes\nend 2\n",
            "jkbase-capabilities v2\nmailboxes\nend 1\n",
            "jkbase-capabilities v1\nmailboxes\n<html>\nend 2\n",
        ] {
            assert_eq!(can_do(bad, &MAILBOXES), None, "{bad:?}");
        }
    }

    #[test]
    fn names_are_safe_in_a_line() {
        for n in [MAILBOXES, PLATFORM_MAIL_DOMAIN] {
            assert!(valid_name(n.name) && !n.services.is_empty());
        }
        for bad in ["", "-a", "a b", "a\nb", "A", "é", &"a".repeat(65)] {
            assert!(!valid_name(bad), "{bad:?}");
        }
    }
}
