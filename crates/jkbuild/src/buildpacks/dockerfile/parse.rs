//! A Dockerfile, split into its instructions — just enough of the grammar for the two-phase
//! scan ([`super::scan`]): parser directives (`# escape=`), comments, line continuations and
//! heredocs (`RUN <<EOF … EOF`), so that a heredoc body or a continued line is never read as
//! an instruction of its own.
//!
//! This parses the tenant's own file inside the tenant's own build VM (design §4.2: not
//! P0-3): a parser gap hurts only that build, and buildah, not this, is what builds. It never
//! fails; text it can't make sense of becomes an instruction the scan ignores.

/// One instruction, its continuation lines joined.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Instruction {
    /// 1-based line the instruction starts on.
    pub line: usize,
    /// The instruction word, upper-cased (`FROM`, `RUN`, …).
    pub keyword: String,
    /// Everything after the keyword, trimmed (heredoc bodies not included).
    pub args: String,
}

/// The Dockerfile escape character: `\` unless an `# escape=` directive says `` ` ``.
pub(super) fn escape_char(text: &str) -> char {
    for line in text.lines() {
        let Some(rest) = line.trim().strip_prefix('#') else {
            // Directives are only read before the first instruction, comment or blank line.
            break;
        };
        let Some((key, value)) = rest.split_once('=') else {
            break;
        };
        let key = key.trim().to_ascii_lowercase();
        if !key.chars().all(|c| c.is_ascii_alphabetic()) || key.is_empty() {
            break;
        }
        if key == "escape" {
            return match value.trim() {
                "`" => '`',
                _ => '\\',
            };
        }
    }
    '\\'
}

/// Split a Dockerfile into its instructions. Pure.
pub(super) fn parse(text: &str) -> Vec<Instruction> {
    let escape = escape_char(text);
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let start = i;
        let first = lines[i];
        i += 1;
        if is_blank_or_comment(first) {
            continue;
        }
        // Join continuation lines: a line ending in the escape character continues onto the
        // next; comment and blank lines inside a continuation are skipped (as Docker does).
        let mut logical = String::new();
        let mut current = first;
        loop {
            let trimmed = current.trim_end();
            match trimmed.strip_suffix(escape) {
                Some(head) if i < lines.len() => {
                    logical.push_str(head);
                    while i < lines.len() && is_blank_or_comment(lines[i]) {
                        i += 1;
                    }
                    if i >= lines.len() {
                        break;
                    }
                    current = lines[i];
                    i += 1;
                }
                Some(head) => {
                    logical.push_str(head);
                    break;
                }
                None => {
                    logical.push_str(trimmed);
                    break;
                }
            }
        }
        let logical = logical.trim();
        let (keyword, args) = match logical.split_once(char::is_whitespace) {
            Some((k, a)) => (k, a.trim()),
            None => (logical, ""),
        };
        let keyword = keyword.to_ascii_uppercase();
        // Heredoc bodies follow the instruction's line(s): skip each to its terminator.
        if matches!(keyword.as_str(), "RUN" | "COPY" | "ADD") {
            for (word, strip_tabs) in heredoc_words(args) {
                while i < lines.len() {
                    let body = lines[i];
                    i += 1;
                    let body = if strip_tabs {
                        body.trim_start_matches('\t')
                    } else {
                        body
                    };
                    if body == word {
                        break;
                    }
                }
            }
        }
        out.push(Instruction {
            line: start + 1,
            keyword,
            args: args.to_string(),
        });
    }
    out
}

fn is_blank_or_comment(line: &str) -> bool {
    let t = line.trim_start();
    t.is_empty() || t.starts_with('#')
}

/// The heredoc delimiters an instruction opens (`<<EOF`, `<<-EOF`, `<<"EOF"`, `<<'EOF'`), in
/// order, each with whether its body's leading tabs are stripped (`<<-`). Only a whole
/// whitespace-separated word counts, so `$((1<<2))` or `"a<<b"` opens nothing.
pub(super) fn heredoc_words(args: &str) -> Vec<(String, bool)> {
    args.split_whitespace()
        .filter_map(|word| {
            let rest = word.strip_prefix("<<")?;
            if rest.starts_with('<') {
                return None; // a here-string, `<<<`
            }
            let (rest, strip_tabs) = match rest.strip_prefix('-') {
                Some(r) => (r, true),
                None => (rest, false),
            };
            let name = match rest.chars().next() {
                Some(q @ ('"' | '\'')) => rest.strip_prefix(q)?.strip_suffix(q)?,
                _ => rest,
            };
            let mut chars = name.chars();
            let valid = chars
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
            valid.then(|| (name.to_string(), strip_tabs))
        })
        .collect()
}

/// An instruction's leading `--flag[=value]` words and the rest of its arguments. Pure.
pub(super) fn split_flags(args: &str) -> (Vec<&str>, &str) {
    let mut flags = Vec::new();
    let mut rest = args.trim_start();
    while rest.starts_with("--") {
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        flags.push(&rest[..end]);
        rest = rest[end..].trim_start();
    }
    (flags, rest)
}

/// The value of `--name=value` among `flags`, the last one winning (as in Docker).
pub(super) fn flag_value<'a>(flags: &[&'a str], name: &str) -> Option<&'a str> {
    let prefix = format!("--{name}=");
    flags
        .iter()
        .rev()
        .find_map(|f| f.strip_prefix(prefix.as_str()))
}

#[cfg(test)]
#[path = "parse_tests.rs"]
mod tests;
