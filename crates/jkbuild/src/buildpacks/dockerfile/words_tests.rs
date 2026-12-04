//! Each expectation here is what imagebuilder v1.2.21's parser gives, checked against it.

use super::*;

#[test]
fn whitespace_is_the_token_separator_only() {
    assert_eq!(split_ws(" a\tb\u{b}c  d "), ["a", "b", "c", "d"]);
    // A non-breaking space is not a separator.
    assert_eq!(split_ws("a\u{a0}b"), ["a\u{a0}b"]);
    assert_eq!(split_ws_once("RUN  echo hi"), ("RUN", Some("echo hi")));
    assert_eq!(split_ws_once("RUN"), ("RUN", None));
}

#[test]
fn flags_end_at_the_first_word_without_dashes_and_lose_their_quotes() {
    let (flags, rest) = extract_flags("--from=\"b c\" --chown=1:1  src dst").unwrap();
    assert_eq!(flags, ["--from=b c", "--chown=1:1"]);
    assert_eq!(rest, "src dst");
    let (flags, rest) = extract_flags("--a=x\\ y -- --b src").unwrap();
    assert_eq!(flags, ["--a=x y"]);
    assert_eq!(rest, " --b src");
    let (flags, rest) = extract_flags("alpine").unwrap();
    assert!(flags.is_empty());
    assert_eq!(rest, "alpine");
}

#[test]
fn a_non_ascii_flag_is_refused() {
    assert!(extract_flags("--from=caf\u{e9} x y").is_err());
}

#[test]
fn the_last_flag_wins() {
    let flags = ["--from=a".to_string(), "--from=b".to_string()];
    assert_eq!(flag_value(&flags, "from"), Some("b"));
    assert_eq!(flag_value(&flags, "platform"), None);
}

#[test]
fn the_json_form_needs_an_array_of_strings() {
    assert_eq!(
        json_array(" [\"a\", \"b c\"]").unwrap(),
        Some(vec!["a".into(), "b c".into()])
    );
    // Go's decoder ignores what follows the array.
    assert_eq!(
        json_array("[\"a\"] trailing").unwrap(),
        Some(vec!["a".into()])
    );
    assert_eq!(json_array("a b").unwrap(), None);
    assert_eq!(json_array("[not json").unwrap(), None);
    assert!(json_array("[1, 2]").is_err());
    assert!(json_array("[\"\\ud800\" oops").is_err());
}

#[test]
fn parse_words_keeps_quotes_and_escapes_in_their_word() {
    assert_eq!(
        parse_words("A=\"x y\" B='p q' C=a\\ b", '\\'),
        ["A=\"x y\"", "B='p q'", "C=a\\ b"]
    );
    assert_eq!(parse_words("A=`  b", '`'), ["A=` ", "b"]);
    assert_eq!(parse_words("A=\"\"", '\\'), ["A=\"\""]);
    assert!(parse_words("   ", '\\').is_empty());
}
