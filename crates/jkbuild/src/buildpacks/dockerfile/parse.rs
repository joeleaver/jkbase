//! A Dockerfile, split into its instructions exactly as buildah splits it, for the two-phase
//! scan ([`super::scan`]). buildah 1.44 parses with its vendored imagebuilder v1.2.21
//! (`dockerfile/parser/parser.go`, `Parse`), not with BuildKit's frontend; this follows that
//! code: the byte-order mark, the escape directive, comments, line continuations, the
//! keyword/flags split ([`super::words`]) and heredoc bodies ([`super::heredoc`]), so that a
//! heredoc body or a continued line is never read as an instruction of its own, and no
//! instruction buildah runs is hidden from the scan.
//!
//! The scan runs inside the tenant's own build VM (design §4.2: not P0-3), but it decides
//! what two-phase mode allows, so where buildah's reading can't be reproduced with
//! certainty the Dockerfile is refused, never guessed at. Text buildah itself rejects (an
//! unterminated heredoc, a bad escape directive) is refused too: it could not build anyway.

use super::heredoc::{Heredoc, heredocs_from_line};
use super::words::{extract_flags, json_array, split_ws_once};
use anyhow::{Result, anyhow, bail};

/// One instruction, its continuation lines joined.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Instruction {
    /// 1-based line the instruction starts on.
    pub line: usize,
    /// The instruction word, upper-cased (`FROM`, `RUN`, …).
    pub keyword: String,
    /// Everything after the keyword, trimmed (heredoc bodies not included); for messages.
    pub args: String,
    /// The leading `--flag[=value]` words, quotes removed.
    pub flags: Vec<String>,
    /// The arguments after the flags, trimmed.
    pub rest: String,
    /// The heredocs it opens, in order.
    pub heredocs: Vec<Heredoc>,
}

/// A Dockerfile's instructions and its escape character.
#[derive(Debug)]
pub(super) struct Parsed {
    pub instructions: Vec<Instruction>,
    /// `\` unless an `# escape=` directive says `` ` ``.
    pub escape: char,
}

const BOM: char = '\u{feff}';

/// Split a Dockerfile into its instructions. Pure.
pub(super) fn parse(text: &str) -> Result<Parsed> {
    // `Parse` strips a byte-order mark from the first line only. Go's lexer skips one at the
    // start of a word and nowhere else: refuse any other rather than guess.
    let text = text.strip_prefix(BOM).unwrap_or(text);
    if let Some(at) = text.find(BOM) {
        let line = text[..at].matches('\n').count() + 1;
        bail!(
            "line {line}: a byte-order mark (U+FEFF) inside the Dockerfile can't be read as buildah does"
        );
    }
    let lines: Vec<&str> = text.lines().collect();
    let mut directives = Directives::default();
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let start = i;
        let first = lines[i].trim_start();
        i += 1;
        directives
            .read(first)
            .map_err(|e| anyhow!("line {}: {e}", start + 1))?;
        let escape = directives.escape;
        let (head, mut ended) = trim_continuation(strip_comment(first), escape);
        if ended && head.is_empty() {
            continue;
        }
        let mut logical = head.to_string();
        // A continuation skips comment and blank lines (as buildah does).
        while !ended && i < lines.len() {
            let next = lines[i];
            i += 1;
            let t = next.trim_start();
            if t.is_empty() || t.starts_with('#') {
                continue;
            }
            let (part, end) = trim_continuation(next, escape);
            logical.push_str(part);
            ended = end;
        }
        let mut ins = instruction(start + 1, &logical)?;
        if can_contain_heredoc(&ins)? && logical.contains("<<") {
            ins.heredocs = heredocs_from_line(&logical).map_err(|e| {
                anyhow!("line {}: `{} {}`: {}", ins.line, ins.keyword, ins.args, e.0)
            })?;
            for doc in &ins.heredocs {
                i = skip_body(&lines, i, doc).ok_or_else(|| {
                    anyhow!(
                        "line {}: heredoc `{}` is never terminated",
                        ins.line,
                        doc.name
                    )
                })?;
            }
        }
        out.push(ins);
    }
    Ok(Parsed {
        instructions: out,
        escape: directives.escape,
    })
}

/// The parser directives buildah reads (imagebuilder's `possibleParserDirective`): only
/// `escape`, only on the leading lines, and the first line that isn't one ends them — a
/// `# syntax=` line included, unlike BuildKit.
struct Directives {
    escape: char,
    done: bool,
    escape_seen: bool,
}

impl Default for Directives {
    fn default() -> Self {
        Directives {
            escape: '\\',
            done: false,
            escape_seen: false,
        }
    }
}

impl Directives {
    /// Read one (left-trimmed) leading line.
    fn read(&mut self, line: &str) -> Result<()> {
        if self.done {
            return Ok(());
        }
        let Some(c) = escape_directive(&line.to_lowercase()) else {
            self.done = true;
            return Ok(());
        };
        if self.escape_seen {
            bail!("only one escape parser directive can be used");
        }
        self.escape_seen = true;
        match c {
            '\\' | '`' => self.escape = c,
            _ => bail!("invalid escape directive {c:?}: it must be ` or \\"),
        }
        Ok(())
    }
}

/// `^#[ \t]*escape[ \t]*=[ \t]*(.).*$` on the lower-cased line: the character it names.
fn escape_directive(line: &str) -> Option<char> {
    let blank = [' ', '\t'];
    let r = line.strip_prefix('#')?.trim_start_matches(blank);
    let r = r.strip_prefix("escape")?.trim_start_matches(blank);
    let r = r.strip_prefix('=')?;
    // `[ \t]*` is greedy but gives back one character if nothing else follows.
    r.trim_start_matches(blank)
        .chars()
        .next()
        .or_else(|| r.chars().last())
}

/// `trimComments` (`^#.*$`): a line starting with `#` is empty.
fn strip_comment(line: &str) -> &str {
    if line.starts_with('#') { "" } else { line }
}

/// `trimContinuationCharacter` (`\<escape>[ \t]*$`): the line without a trailing escape
/// character, and whether the instruction ends here. An escaped escape character at the end
/// still continues, as in buildah.
fn trim_continuation(line: &str, escape: char) -> (&str, bool) {
    match line.trim_end_matches([' ', '\t']).strip_suffix(escape) {
        Some(head) => (head, false),
        None => (line, true),
    }
}

/// `newNodeFromLine`/`splitCommand`: the keyword (lower-cased by buildah, upper-cased here),
/// the flags and the arguments.
fn instruction(line: usize, logical: &str) -> Result<Instruction> {
    let (keyword, after) = split_ws_once(logical.trim());
    let keyword = keyword.to_lowercase().to_ascii_uppercase();
    let after = after.unwrap_or("");
    let (flags, rest) =
        extract_flags(after).map_err(|e| anyhow!("line {line}: `{keyword} {after}`: {e}"))?;
    Ok(Instruction {
        line,
        keyword,
        args: after.trim().to_string(),
        flags,
        rest: rest.trim().to_string(),
        heredocs: Vec::new(),
    })
}

/// `canContainHeredoc`: a shell-form `RUN`, `COPY` or `ADD`, or an `ONBUILD` of one.
fn can_contain_heredoc(ins: &Instruction) -> Result<bool> {
    let inner;
    let ins = if ins.keyword == "ONBUILD" {
        if ins.rest.is_empty() {
            return Ok(false);
        }
        inner = instruction(ins.line, &ins.rest)?;
        &inner
    } else {
        ins
    };
    let json = |what: &str| {
        json_array(&ins.rest).map_err(|e| anyhow!("line {}: `{what} {}`: {e}", ins.line, ins.args))
    };
    Ok(match ins.keyword.as_str() {
        "RUN" | "COPY" | "ADD" => json(&ins.keyword)?.is_none(),
        _ => false,
    })
}

/// The index after `doc`'s terminator, reading from `lines[from]`; `None` if it never comes.
fn skip_body(lines: &[&str], from: usize, doc: &Heredoc) -> Option<usize> {
    let mut i = from;
    while i < lines.len() {
        let mut body = lines[i].trim_end_matches(['\r', '\n']);
        i += 1;
        if doc.chomp {
            body = body.trim_start_matches('\t');
        }
        if body == doc.name {
            return Some(i);
        }
    }
    None
}

#[cfg(test)]
#[path = "parse_tests.rs"]
mod tests;
