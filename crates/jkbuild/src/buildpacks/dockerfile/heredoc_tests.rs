//! Each expectation here is what buildah 1.44's parser gives for the same line, checked
//! against it (imagebuilder v1.2.21 `heredocsFromLine`, BuildKit v0.30.0 lexer).

use super::*;

fn names(line: &str) -> Vec<(String, bool)> {
    heredocs_from_line(line)
        .unwrap_or_else(|e| panic!("{line:?}: {}", e.0))
        .into_iter()
        .map(|h| (h.name, h.chomp))
        .collect()
}

fn one(name: &str, chomp: bool) -> Vec<(String, bool)> {
    vec![(name.to_string(), chomp)]
}

#[test]
fn plain_chomped_and_quoted_markers() {
    assert_eq!(names("RUN cat <<EOF"), one("EOF", false));
    assert_eq!(names("RUN cat <<-EOF"), one("EOF", true));
    assert_eq!(
        names("RUN cat <<'X' <<\"Y\""),
        vec![("X".to_string(), false), ("Y".to_string(), false)]
    );
    assert_eq!(names("RUN cat <<\"A B\""), one("A B", false));
    assert_eq!(names("RUN cat <<\"$A\""), one("$A", false));
    assert_eq!(names("RUN cat <<E\\OF"), one("EOF", false));
}

#[test]
fn an_fd_prefix_or_a_space_after_the_marker_still_opens_one() {
    assert_eq!(names("RUN 0<<EOF cat"), one("EOF", false));
    assert_eq!(names("RUN cat 12<<EOF"), one("EOF", false));
    assert_eq!(names("RUN cat << EOF"), one("EOF", false));
}

#[test]
fn the_name_is_the_rest_of_the_word() {
    assert_eq!(names("RUN cat <<EOF;echo"), one("EOF;echo", false));
    assert_eq!(names("RUN cat <<EOF>out"), one("EOF>out", false));
    assert_eq!(names("RUN cat <<1x"), one("1x", false));
}

#[test]
fn forms_that_open_none() {
    for line in [
        "RUN echo \"a <<EOF b\"",
        "RUN echo 'a <<EOF b'",
        "RUN cat \\<<EOF",
        "RUN x=<<EOF",
        "RUN cat <<-  EOF",
        "RUN cat <<${X:-EOF}",
        "RUN echo ${} <<EOF",
        "RUN echo 'open <<EOF",
        "RUN echo $((1<<2))",
        "RUN cat <<<word",
        "RUN cat <<",
    ] {
        assert!(names(line).is_empty(), "{line}");
    }
}

#[test]
fn a_non_ascii_variable_name_is_refused_rather_than_guessed() {
    assert!(heredocs_from_line("RUN echo $\u{e9} <<EOF").is_err());
}

#[test]
fn parse_heredoc_reads_one_word() {
    let h = parse_heredoc("<<-'END'").unwrap().unwrap();
    assert_eq!((h.name.as_str(), h.chomp), ("END", true));
    assert!(parse_heredoc("src").unwrap().is_none());
    assert!(parse_heredoc("a<<EOF").unwrap().is_none());
}
