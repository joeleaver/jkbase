//! Each expectation here is what buildah 1.44's parser (imagebuilder v1.2.21, BuildKit
//! v0.30.0's lexer) gives for the same text, checked against it.

use super::*;

fn parsed(text: &str) -> Parsed {
    parse(text).unwrap_or_else(|e| panic!("{text:?}: {e:#}"))
}

fn kw(text: &str) -> Vec<(usize, String, String)> {
    parsed(text)
        .instructions
        .into_iter()
        .map(|i| (i.line, i.keyword, i.args))
        .collect()
}

fn keywords(text: &str) -> Vec<String> {
    parsed(text)
        .instructions
        .into_iter()
        .map(|i| i.keyword)
        .collect()
}

fn heredoc_names(text: &str) -> Vec<Vec<String>> {
    parsed(text)
        .instructions
        .into_iter()
        .map(|i| i.heredocs.into_iter().map(|h| h.name).collect())
        .collect()
}

fn escape_of(text: &str) -> char {
    parsed(text).escape
}

#[test]
fn instructions_are_split_with_their_lines_and_upper_cased_keywords() {
    let text = "# a comment\n\nfrom alpine AS Base\nrun echo hi\n";
    assert_eq!(
        kw(text),
        vec![
            (3, "FROM".into(), "alpine AS Base".into()),
            (4, "RUN".into(), "echo hi".into()),
        ]
    );
}

#[test]
fn continuations_are_joined_skipping_comments_and_blank_lines_inside_them() {
    let text = "RUN apt-get update && \\\n# comment inside\n\n    apt-get install x\nCOPY a b\n";
    let got = kw(text);
    assert_eq!(got.len(), 2);
    assert_eq!(got[0].0, 1);
    assert_eq!(got[0].2, "apt-get update &&     apt-get install x");
    assert_eq!(got[1], (5, "COPY".into(), "a b".into()));
}

#[test]
fn a_trailing_continuation_at_end_of_file_ends_the_instruction() {
    assert_eq!(kw("RUN echo \\"), vec![(1, "RUN".into(), "echo".into())]);
    assert_eq!(
        kw("RUN echo \\\n\n# c\n"),
        vec![(1, "RUN".into(), "echo".into())]
    );
}

#[test]
fn the_escape_directive_changes_the_continuation_character() {
    let text = "# escape=`\nFROM mcr/windows\nRUN dir `\n  C:\\\nADD https://x/y z\n";
    assert_eq!(escape_of(text), '`');
    let got = kw(text);
    assert_eq!(got[1].2, "dir   C:\\");
    // The backslash ending `C:\` is not a continuation under `` ` ``.
    assert_eq!(got[2], (5, "ADD".into(), "https://x/y z".into()));
}

#[test]
fn directives_are_read_only_on_the_leading_lines() {
    assert_eq!(escape_of("FROM a\n# escape=`\n"), '\\');
    assert_eq!(escape_of("# just a comment\n# escape=`\nFROM a"), '\\');
    assert_eq!(escape_of("#ESCAPE = `\nFROM a"), '`');
    // Unlike BuildKit, buildah's parser ends the directives at a `# syntax=` line.
    assert_eq!(
        escape_of("# syntax=docker/dockerfile:1\n# escape=`\nFROM a"),
        '\\'
    );
}

#[test]
fn a_bad_or_repeated_escape_directive_is_refused_as_buildah_refuses_it() {
    assert!(parse("# escape=x\nFROM a").is_err());
    assert!(parse("# escape=`\n# escape=`\nFROM a").is_err());
}

#[test]
fn a_leading_byte_order_mark_is_skipped() {
    let text = "\u{feff}# escape=`\nFROM a\nRUN x `\n y\n";
    assert_eq!(escape_of(text), '`');
    assert_eq!(kw(text)[1], (3, "RUN".into(), "x  y".into()));
    assert_eq!(keywords("\u{feff}FROM a\n"), ["FROM"]);
}

#[test]
fn a_byte_order_mark_anywhere_else_is_refused() {
    let err = parse("FROM a\n\u{feff}RUN x\n").unwrap_err();
    assert!(format!("{err}").contains("line 2"), "{err}");
}

#[test]
fn heredoc_bodies_are_not_read_as_instructions() {
    let text = "\
FROM a
RUN <<EOF
ADD https://evil/x /x
FROM b
EOF
COPY <<-'END' /etc/x
\tFROM c
\tEND
RUN cat <<A <<\"B\"
ADD http://one /1
A
ADD http://two /2
B
RUN echo done
";
    assert_eq!(keywords(text), ["FROM", "RUN", "COPY", "RUN", "RUN"]);
}

#[test]
fn a_quoted_heredoc_marker_opens_nothing() {
    let text = "FROM a\nRUN echo \"a <<EOF b\"\nADD https://e/x /x\n";
    assert_eq!(keywords(text), ["FROM", "RUN", "ADD"]);
}

#[test]
fn the_heredoc_forms_buildah_opens() {
    let body = "\nADD https://e/x /x\nEOF\n";
    // An fd prefix, a space after `<<`, and an ONBUILD of a RUN.
    for line in ["RUN 0<<EOF cat", "RUN cat << EOF", "ONBUILD RUN <<EOF"] {
        let text = format!("FROM a\n{line}{body}");
        assert_eq!(keywords(&text).len(), 2, "{line}");
        assert_eq!(heredoc_names(&text)[1], ["EOF"], "{line}");
    }
    // The name is the rest of the word, quotes removed.
    let text = "FROM a\nRUN cat <<EOF;echo\nx\nEOF;echo\nRUN cat <<\"A B\"\nx\nA B\n";
    assert_eq!(
        heredoc_names(text),
        [
            vec![],
            vec!["EOF;echo".to_string()],
            vec!["A B".to_string()]
        ]
    );
}

#[test]
fn the_heredoc_forms_buildah_does_not_open() {
    for line in [
        "RUN cat <<-  EOF",
        "RUN cat <<${X:-EOF}",
        "RUN echo ${} <<EOF",
        "RUN [\"sh\", \"<<EOF\"]",
        "RUN echo $((1<<2))",
        "RUN cat <<<word",
    ] {
        let text = format!("FROM a\n{line}\nADD https://e/x /x\nEOF\n");
        assert_eq!(keywords(&text), ["FROM", "RUN", "ADD", "EOF"], "{line}");
    }
}

#[test]
fn an_unterminated_heredoc_is_refused() {
    let err = parse("FROM a\nRUN cat <<EOF\nnever").unwrap_err();
    assert!(format!("{err}").contains("never terminated"), "{err}");
}

#[test]
fn flags_are_split_from_the_arguments_with_quotes_removed() {
    let ins = &parsed("COPY --from=\"b c\" --chown=1:1  src dst").instructions[0];
    assert_eq!(ins.flags, ["--from=b c", "--chown=1:1"]);
    assert_eq!(ins.rest, "src dst");
    let ins = &parsed("FROM alpine").instructions[0];
    assert!(ins.flags.is_empty());
    assert_eq!(ins.rest, "alpine");
}
