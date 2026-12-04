use super::*;

fn kw(text: &str) -> Vec<(usize, String, String)> {
    parse(text)
        .into_iter()
        .map(|i| (i.line, i.keyword, i.args))
        .collect()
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
    assert_eq!(escape_char(text), '`');
    let got = kw(text);
    assert_eq!(got[1].2, "dir   C:\\");
    // The backslash ending `C:\` is not a continuation under `` ` ``.
    assert_eq!(got[2], (5, "ADD".into(), "https://x/y z".into()));
}

#[test]
fn directives_are_read_only_at_the_top() {
    assert_eq!(escape_char("FROM a\n# escape=`\n"), '\\');
    assert_eq!(
        escape_char("# syntax=docker/dockerfile:1\n# escape=`\nFROM a"),
        '`'
    );
    assert_eq!(escape_char("# just a comment\n# escape=`\nFROM a"), '\\');
    assert_eq!(escape_char("# escape=x\nFROM a"), '\\');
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
    let got: Vec<String> = parse(text).into_iter().map(|i| i.keyword).collect();
    assert_eq!(got, ["FROM", "RUN", "COPY", "RUN", "RUN"]);
}

#[test]
fn heredoc_words_need_a_whole_word_and_a_valid_name() {
    assert_eq!(heredoc_words("<<EOF"), vec![("EOF".to_string(), false)]);
    assert_eq!(heredoc_words("<<-EOF"), vec![("EOF".to_string(), true)]);
    assert_eq!(
        heredoc_words("cat <<'X' <<\"Y\""),
        vec![("X".to_string(), false), ("Y".to_string(), false)]
    );
    assert!(heredoc_words("echo $((1<<2))").is_empty());
    assert!(heredoc_words("cat <<<word").is_empty());
    assert!(heredoc_words("<<1x").is_empty());
    assert!(heredoc_words("<<'unterminated").is_empty());
}

#[test]
fn flags_are_split_from_the_arguments_and_the_last_one_wins() {
    let (flags, rest) = split_flags("--from=build --chown=1:1  src dst");
    assert_eq!(flags, ["--from=build", "--chown=1:1"]);
    assert_eq!(rest, "src dst");
    assert_eq!(flag_value(&flags, "from"), Some("build"));
    assert_eq!(flag_value(&["--from=a", "--from=b"], "from"), Some("b"));
    assert_eq!(flag_value(&flags, "platform"), None);
    let (flags, rest) = split_flags("alpine");
    assert!(flags.is_empty());
    assert_eq!(rest, "alpine");
}
