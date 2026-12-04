use super::*;

fn scope(closed: bool, vars: &[(&str, Option<&str>)]) -> Scope {
    Scope {
        vars: vars
            .iter()
            .map(|(n, v)| {
                let var = match v {
                    Some(v) => Var::Known(v.to_string()),
                    None => Var::Unset,
                };
                (n.to_string(), var)
            })
            .collect(),
        closed,
    }
}

#[test]
fn plain_and_braced_references_expand() {
    let s = scope(true, &[("A", Some("x")), ("B_2", Some("y"))]);
    assert_eq!(s.expand("$A/${B_2}-$A.").unwrap(), "x/y-x.");
    assert_eq!(s.expand("no vars").unwrap(), "no vars");
}

#[test]
fn a_lone_or_escaped_dollar_is_literal() {
    let s = scope(true, &[("A", Some("x"))]);
    assert_eq!(s.expand("cost $ 5 $").unwrap(), "cost $ 5 $");
    assert_eq!(s.expand("\\$A").unwrap(), "$A");
    assert_eq!(s.expand("'$A'").unwrap(), "$A");
    // buildah's word processing always escapes with `\`, whatever the escape directive.
    assert_eq!(s.expand("`$A").unwrap(), "`x");
}

#[test]
fn quotes_and_escapes_are_removed_as_buildah_removes_them() {
    // Each expectation is what imagebuilder v1.2.21's `ProcessWord` gives.
    let s = scope(true, &[("A", Some("abc"))]);
    let e = |t: &str| s.expand(t).unwrap();
    assert_eq!(e("https\\://e/x"), "https://e/x");
    assert_eq!(e("htt\"ps\"://e/x"), "https://e/x");
    assert_eq!(e("h'tt'ps://e"), "https://e");
    assert_eq!(e("\"a b\"c"), "a bc");
    assert_eq!(e("a\\ b"), "a b");
    assert_eq!(e("a\\"), "a");
    // Inside double quotes only `\"`, `\$` and `\\` are escapes.
    assert_eq!(e("\"\\x\""), "\\x");
    assert_eq!(e("\"\\$A\\\"x\""), "$A\"x");
    assert_eq!(e("${X:-a\\}b}"), "a}b");
}

#[test]
fn default_and_alternative_forms_follow_the_shell() {
    let s = scope(
        true,
        &[("SET", Some("v")), ("EMPTY", Some("")), ("NONE", None)],
    );
    let e = |t: &str| s.expand(t).unwrap();
    assert_eq!(e("${SET:-d}"), "v");
    assert_eq!(e("${EMPTY:-d}"), "d");
    assert_eq!(e("${NONE:-d}"), "d");
    assert_eq!(e("${MISSING:-d}"), "d");
    assert_eq!(e("${SET:+alt}"), "alt");
    assert_eq!(e("${EMPTY:+alt}"), "");
    assert_eq!(e("${NONE:+alt}"), "");
    assert_eq!(e("${SET:?err}"), "v");
    assert_eq!(e("${MISSING:?err}"), "err");
    // A word can itself hold a reference.
    assert_eq!(e("${NONE:-${SET}x}"), "vx");
}

#[test]
fn a_closed_scope_knows_an_undeclared_name_has_no_value() {
    // A bare reference to it is refused rather than read as empty (`FROM $BASE` with no
    // default must not become `FROM ""`), but the default forms can rely on its absence.
    let s = scope(true, &[("U", None)]);
    assert_eq!(s.expand("a${X}b"), Err(Unresolved::NoValue("X".into())));
    assert_eq!(s.expand("$U"), Err(Unresolved::NoValue("U".into())));
    assert_eq!(s.expand("${X:-d}${U:-e}${X:+f}").unwrap(), "de");
}

#[test]
fn an_open_scope_cannot_know_an_undeclared_or_valueless_name() {
    let s = scope(false, &[("K", Some("k")), ("U", None)]);
    assert_eq!(s.expand("$K").unwrap(), "k");
    assert_eq!(s.expand("$X"), Err(Unresolved::NoValue("X".into())));
    assert_eq!(s.expand("${U}"), Err(Unresolved::NoValue("U".into())));
    // Even with a default: the base image's ENV could supply the value.
    assert_eq!(s.expand("${X:-d}"), Err(Unresolved::NoValue("X".into())));
}

#[test]
fn forms_the_scan_does_not_evaluate_are_unsupported() {
    let s = scope(true, &[("A", Some("abc"))]);
    for text in ["${A#a}", "${A%c}", "${A/b/x}", "${}", "${A:%}", "$\u{e9}x"] {
        assert!(
            matches!(s.expand(text), Err(Unresolved::Unsupported(_))),
            "{text} must be unsupported"
        );
    }
}

#[test]
fn text_buildah_refuses_is_malformed() {
    let s = scope(true, &[("A", Some("abc")), ("EMPTY", Some(""))]);
    for text in [
        "${EMPTY-d}",
        "${A+x}",
        "${A",
        "\"open",
        "'open",
        "${X:?}",
        "${A:-x",
    ] {
        assert!(
            matches!(s.expand(text), Err(Unresolved::Malformed(_))),
            "{text} must be malformed"
        );
    }
}

#[test]
fn an_unknown_value_in_a_word_that_is_not_used_does_not_matter() {
    let s = scope(false, &[("SET", Some("v"))]);
    assert_eq!(s.expand("${SET:-$UNKNOWN}").unwrap(), "v");
    assert_eq!(
        s.expand("${SET:+$UNKNOWN}"),
        Err(Unresolved::NoValue("UNKNOWN".into()))
    );
}

#[test]
fn a_positional_name_is_one_digit() {
    let s = scope(true, &[]);
    assert_eq!(s.expand("$1"), Err(Unresolved::NoValue("1".into())));
    assert_eq!(s.expand("${1:-d}2").unwrap(), "d2");
}

#[test]
fn the_global_scope_knows_the_platform_args() {
    let g = Scope::global();
    assert!(g.closed);
    let platform = g.expand("$TARGETPLATFORM").unwrap();
    assert!(platform.starts_with("linux/"), "{platform}");
    assert_eq!(g.expand("${TARGETOS}").unwrap(), "linux");
    assert_eq!(g.expand("[$TARGETVARIANT]").unwrap(), "[]");
    if std::env::consts::ARCH == "x86_64" {
        assert_eq!(platform, "linux/amd64");
        assert_eq!(g.expand("$BUILDARCH").unwrap(), "amd64");
    }
}
