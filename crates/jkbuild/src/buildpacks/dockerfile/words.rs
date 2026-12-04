//! How buildah cuts an instruction's text into words, ported from the parser it vendors
//! (`github.com/openshift/imagebuilder` v1.2.21, `dockerfile/parser`): the `--flag` prefix,
//! whitespace-delimited arguments, the JSON form, and the quote-aware words of `ARG`/`ENV`.
//! Each function names the Go function it mirrors: the scan must cut the text exactly as
//! buildah does, or it would check different words from the ones buildah builds with.

use anyhow::{Result, bail};

/// `tokenWhitespace` (`[\t\v\f\r ]+`): the separator between an instruction's keyword and its
/// arguments, and between whitespace-delimited arguments. Narrower than Unicode whitespace.
pub(super) fn is_token_space(c: char) -> bool {
    matches!(c, '\t' | '\u{b}' | '\u{c}' | '\r' | ' ')
}

/// `tokenWhitespace.Split(text, -1)` on trimmed text: its words, quotes and all
/// (`parseStringsWhitespaceDelimited`).
pub(super) fn split_ws(text: &str) -> Vec<&str> {
    text.split(is_token_space)
        .filter(|w| !w.is_empty())
        .collect()
}

/// `tokenWhitespace.Split(text, 2)`: the first word and the rest after its separator.
pub(super) fn split_ws_once(text: &str) -> (&str, Option<&str>) {
    match text.find(is_token_space) {
        Some(at) => (
            &text[..at],
            Some(text[at..].trim_start_matches(is_token_space)),
        ),
        None => (text, None),
    }
}

/// Go's `unicode.IsSpace` of a byte read as a rune, for the ASCII range.
fn is_go_space(b: u8) -> bool {
    matches!(b, b'\t' | b'\n' | 0x0b | 0x0c | b'\r' | b' ')
}

/// `extractBuilderFlags`: the leading `--flag` words (quotes removed, `\` escaping the next
/// character whatever the escape directive says) and the rest of the line. Go walks this
/// byte by byte, so a non-ASCII byte inside a flag would be read as Latin-1 (`0x85` and `0xA0`
/// as spaces): refused rather than imitated.
pub(super) fn extract_flags(line: &str) -> Result<(Vec<String>, &str)> {
    #[derive(Clone, Copy, PartialEq)]
    enum Phase {
        Spaces,
        Word,
        Quote(u8),
    }
    let bytes = line.as_bytes();
    let mut flags = Vec::new();
    let mut phase = Phase::Spaces;
    let mut word: Vec<u8> = Vec::new();
    let mut blank_ok = false;
    let mut pos = 0;
    loop {
        if phase == Phase::Spaces {
            let Some(&b) = bytes.get(pos) else {
                break;
            };
            if is_go_space(b) {
                pos += 1;
                continue;
            }
            if b != b'-' || bytes.get(pos + 1) != Some(&b'-') {
                return Ok((flags, &line[pos..]));
            }
            phase = Phase::Word;
        }
        let Some(&b) = bytes.get(pos) else {
            if word != b"--" && (blank_ok || !word.is_empty()) {
                flags.push(ascii(word)?);
            }
            break;
        };
        match phase {
            Phase::Word if is_go_space(b) => {
                if word == b"--" {
                    return Ok((flags, &line[pos..]));
                }
                if blank_ok || !word.is_empty() {
                    flags.push(ascii(std::mem::take(&mut word))?);
                }
                word.clear();
                blank_ok = false;
                phase = Phase::Spaces;
            }
            Phase::Word if b == b'\'' || b == b'"' => {
                phase = Phase::Quote(b);
                blank_ok = true;
            }
            Phase::Quote(q) if b == q => phase = Phase::Word,
            Phase::Word | Phase::Quote(_) if b == b'\\' => {
                if pos + 1 == bytes.len() {
                    // A trailing `\` is dropped (and closes an open quote).
                    phase = Phase::Word;
                } else {
                    pos += 1;
                    word.push(bytes[pos]);
                }
            }
            _ => word.push(b),
        }
        pos += 1;
    }
    Ok((flags, ""))
}

fn ascii(word: Vec<u8>) -> Result<String> {
    if !word.is_ascii() {
        bail!(
            "a `--` flag holds a non-ASCII character, which this build can't read as buildah does"
        );
    }
    Ok(String::from_utf8(word)?)
}

/// The value of `--name=value` among `flags`, the last one winning.
pub(super) fn flag_value<'a>(flags: &'a [String], name: &str) -> Option<&'a str> {
    let prefix = format!("--{name}=");
    flags
        .iter()
        .rev()
        .find_map(|f| f.strip_prefix(prefix.as_str()))
}

/// `parseJSON`: the JSON-form arguments (`["a", "b"]`), `None` when the text isn't a JSON
/// array (buildah then reads it as shell form), or an error when buildah fails the whole
/// Dockerfile (a JSON array holding something other than strings). As with Go's
/// `json.Decoder`, text after the array is ignored. A `\u` escape serde rejects but Go may
/// accept (a lone UTF-16 surrogate) is refused rather than guessed.
pub(super) fn json_array(rest: &str) -> Result<Option<Vec<String>>> {
    use serde::Deserialize;
    let rest = rest.trim_start();
    if !rest.starts_with('[') {
        return Ok(None);
    }
    let mut de = serde_json::Deserializer::from_str(rest);
    match Vec::<serde_json::Value>::deserialize(&mut de) {
        Ok(values) => values
            .into_iter()
            .map(|v| match v {
                serde_json::Value::String(s) => Ok(s),
                _ => bail!("a JSON-form argument list must hold only strings"),
            })
            .collect::<Result<Vec<_>>>()
            .map(Some),
        Err(_) if rest.contains("\\u") => bail!(
            "a JSON-form argument list with `\\u` escapes this build can't read as buildah does"
        ),
        Err(_) => Ok(None),
    }
}

/// `parseWords`: whitespace-separated words, a quoted part (`A="x y"`) kept in its word with
/// its quotes, the escape character kept with the character it escapes. `ARG` and `ENV` are
/// split this way; each word is then expanded ([`super::expand`]).
pub(super) fn parse_words(rest: &str, escape: char) -> Vec<String> {
    let chars: Vec<char> = rest.chars().collect();
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote: Option<char> = None;
    let mut in_word = false;
    let mut blank_ok = false;
    let mut i = 0;
    while i < chars.len() {
        let mut ch = chars[i];
        i += 1;
        if !in_word {
            if ch.is_whitespace() {
                continue;
            }
            in_word = true;
        }
        match quote {
            None => {
                if ch.is_whitespace() {
                    if blank_ok || !word.is_empty() {
                        words.push(std::mem::take(&mut word));
                    }
                    in_word = false;
                    blank_ok = false;
                    continue;
                }
                if ch == '\'' || ch == '"' {
                    quote = Some(ch);
                    blank_ok = true;
                }
                if ch == escape {
                    let Some(&next) = chars.get(i) else {
                        continue; // an escape at the end is dropped
                    };
                    word.push(ch);
                    ch = next;
                    i += 1;
                }
                word.push(ch);
            }
            Some(q) => {
                if ch == q {
                    quote = None;
                }
                if ch == escape && q != '\'' {
                    let Some(&next) = chars.get(i) else {
                        quote = None;
                        continue;
                    };
                    word.push(ch);
                    ch = next;
                    i += 1;
                }
                word.push(ch);
            }
        }
    }
    if in_word && (blank_ok || !word.is_empty()) {
        words.push(word);
    }
    words
}

#[cfg(test)]
#[path = "words_tests.rs"]
mod tests;
