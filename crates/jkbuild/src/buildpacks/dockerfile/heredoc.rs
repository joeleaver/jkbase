//! Which heredocs an instruction opens, exactly as buildah decides it. buildah 1.44's parser
//! (imagebuilder v1.2.21 `heredocsFromLine`) splits the whole instruction line into words with
//! BuildKit v0.30.0's shell lexer (`frontend/dockerfile/shell/lex.go`: raw quotes, raw escapes,
//! unset variables left as written, escape `\` whatever the escape directive says), then reads
//! each word with BuildKit's `ParseHeredoc` (`^(\d*)<<(-?)\s*([^<]*)$`). This ports both.
//!
//! Quirks kept on purpose, because buildah has them: `<< EOF` (space after `<<`) opens a
//! heredoc but `<<- EOF` doesn't; the name is the whole rest of the word (`<<EOF;x` is named
//! `EOF;x`); a line the lexer can't read (`${}`, an unclosed quote) opens no heredoc at all;
//! and the lexer shares one word buffer with its nested `${…}` words, so a word holding
//! `${X:-…}` loses what came before it (`<<${X:-EOF}` is not a heredoc).
//!
//! Where Go's Unicode classes would decide the outcome (a non-ASCII character in a `$name`),
//! the line is refused instead ([`Unsure`]).

/// One heredoc an instruction opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Heredoc {
    pub name: String,
    /// `<<-`: the body's leading tabs are stripped (also before the terminator).
    pub chomp: bool,
}

/// The line can't be read the way buildah reads it, or buildah itself refuses it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Unsure(pub String);

/// The lexer gave up on the text (Go returns an error).
#[derive(Debug)]
enum Stop {
    /// A syntax error: Go's lexer returns an error.
    Syntax,
    Unsure(String),
}

/// `heredocsFromLine`: the heredocs `line` (the whole joined instruction) opens, in order.
pub(super) fn heredocs_from_line(line: &str) -> Result<Vec<Heredoc>, Unsure> {
    let words = match Lexer::new(line, true).words() {
        Ok(words) => words,
        // Go ignores the lexer's error and finds no heredoc on the line.
        Err(Stop::Syntax) => return Ok(Vec::new()),
        Err(Stop::Unsure(why)) => return Err(Unsure(why)),
    };
    let mut docs = Vec::new();
    for word in words {
        if let Some(doc) = parse_heredoc(&word)? {
            docs.push(doc);
        }
    }
    Ok(docs)
}

/// `ParseHeredoc`: the heredoc `word` opens, if any. An error is one buildah fails the whole
/// Dockerfile on.
pub(super) fn parse_heredoc(word: &str) -> Result<Option<Heredoc>, Unsure> {
    let rest = word.trim_start_matches(|c: char| c.is_ascii_digit());
    let Some(rest) = rest.strip_prefix("<<") else {
        return Ok(None);
    };
    let (chomp, rest) = match rest.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, rest),
    };
    // RE2's `\s` is `[\t\n\f\r ]`.
    let rest = rest.trim_start_matches(['\t', '\n', '\u{c}', '\r', ' ']);
    if rest.contains('<') || rest.is_empty() {
        return Ok(None);
    }
    let fail = |e: Stop| match e {
        Stop::Syntax => Unsure(format!("the heredoc `{word}` can't be read")),
        Stop::Unsure(why) => Unsure(why),
    };
    let words = Lexer::new(rest, false).words().map_err(fail)?;
    if words.len() != 1 {
        return Ok(None);
    }
    let raw = Lexer::new(rest, true).words().map_err(fail)?;
    if raw.len() != words.len() {
        return Err(Unsure(format!("the heredoc `{word}` can't be read")));
    }
    Ok(Some(Heredoc {
        name: words.into_iter().next().unwrap_or_default(),
        chomp,
    }))
}

/// BuildKit's `shell.Lex` with `SkipUnsetEnv` and an empty environment, escape `\`;
/// `raw` sets both `RawQuotes` and `RawEscapes`.
struct Lexer {
    chars: Vec<char>,
    pos: usize,
    raw_quotes: bool,
    raw_escapes: bool,
    /// Go's `shellWord.wordsBuffer`: ONE buffer, shared by every (nested) word list.
    buf: String,
}

/// Go's `wordsStruct`, minus its buffer (the lexer's shared one).
#[derive(Default)]
struct Words {
    words: Vec<String>,
    in_word: bool,
}

impl Words {
    fn add_char(&mut self, buf: &mut String, ch: char) {
        if ch.is_whitespace() {
            if self.in_word && !buf.is_empty() {
                self.words.push(std::mem::take(buf));
                self.in_word = false;
            }
        } else {
            self.add_raw_char(buf, ch);
        }
    }

    fn add_raw_char(&mut self, buf: &mut String, ch: char) {
        buf.push(ch);
        self.in_word = true;
    }

    fn add_string(&mut self, buf: &mut String, s: &str) {
        for ch in s.chars() {
            self.add_char(buf, ch);
        }
    }

    fn add_raw_string(&mut self, buf: &mut String, s: &str) {
        buf.push_str(s);
        self.in_word = true;
    }

    fn finish(mut self, buf: &mut String) -> Vec<String> {
        if !buf.is_empty() {
            self.words.push(std::mem::take(buf));
        }
        self.words
    }
}

const ESCAPE: char = '\\';

impl Lexer {
    fn new(text: &str, raw: bool) -> Self {
        Lexer {
            chars: text.chars().collect(),
            pos: 0,
            raw_quotes: raw,
            raw_escapes: raw,
            buf: String::new(),
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn next(&mut self) -> Option<char> {
        let c = self.peek();
        self.pos += 1;
        c
    }

    /// `ProcessWords`: the words of the whole text.
    fn words(mut self) -> Result<Vec<String>, Stop> {
        let raw = self.raw_escapes;
        self.process_stop_on(None, raw).map(|(_, words)| words)
    }

    /// `processStopOn`.
    fn process_stop_on(
        &mut self,
        stop: Option<char>,
        raw_escapes: bool,
    ) -> Result<(String, Vec<String>), Stop> {
        let saved = self.raw_escapes;
        self.raw_escapes = raw_escapes;
        let out = self.process_inner(stop);
        self.raw_escapes = saved;
        out
    }

    fn process_inner(&mut self, stop: Option<char>) -> Result<(String, Vec<String>), Stop> {
        let mut result = String::new();
        self.buf.clear();
        let mut words = Words::default();
        while let Some(ch) = self.peek() {
            if stop == Some(ch) {
                self.next();
                let mut buf = std::mem::take(&mut self.buf);
                let words = words.finish(&mut buf);
                self.buf = buf;
                return Ok((result, words));
            }
            let special = match ch {
                '$' => Some(self.process_dollar()?),
                '<' => Some(self.process_possible_heredoc()),
                '\'' => Some(self.process_single_quote()?),
                '"' => Some(self.process_double_quote()?),
                _ => None,
            };
            let mut buf = std::mem::take(&mut self.buf);
            match special {
                Some(tmp) => {
                    result.push_str(&tmp);
                    if ch == '$' {
                        words.add_string(&mut buf, &tmp);
                    } else {
                        words.add_raw_string(&mut buf, &tmp);
                    }
                }
                None => {
                    self.next();
                    if ch == ESCAPE {
                        if self.raw_escapes {
                            words.add_raw_char(&mut buf, ch);
                            result.push(ch);
                        }
                        match self.next() {
                            None => {
                                self.buf = buf;
                                break;
                            }
                            Some(escaped) => {
                                words.add_raw_char(&mut buf, escaped);
                                result.push(escaped);
                            }
                        }
                    } else {
                        words.add_char(&mut buf, ch);
                        result.push(ch);
                    }
                }
            }
            self.buf = buf;
        }
        if stop.is_some() {
            return Err(Stop::Syntax);
        }
        let mut buf = std::mem::take(&mut self.buf);
        let words = words.finish(&mut buf);
        self.buf = buf;
        Ok((result, words))
    }

    fn process_single_quote(&mut self) -> Result<String, Stop> {
        let mut result = String::new();
        let open = self.next().unwrap_or('\'');
        if self.raw_quotes {
            result.push(open);
        }
        loop {
            match self.next() {
                None => return Err(Stop::Syntax),
                Some('\'') => {
                    if self.raw_quotes {
                        result.push('\'');
                    }
                    return Ok(result);
                }
                Some(c) => result.push(c),
            }
        }
    }

    fn process_double_quote(&mut self) -> Result<String, Stop> {
        let mut result = String::new();
        let open = self.next().unwrap_or('"');
        if self.raw_quotes {
            result.push(open);
        }
        loop {
            match self.peek() {
                None => return Err(Stop::Syntax),
                Some('"') => {
                    self.next();
                    if self.raw_quotes {
                        result.push('"');
                    }
                    return Ok(result);
                }
                Some('$') => result.push_str(&self.process_dollar()?),
                Some(_) => {
                    let mut ch = self.next().unwrap_or_default();
                    if ch == ESCAPE {
                        if self.raw_escapes {
                            result.push(ch);
                        }
                        match self.peek() {
                            None => continue,
                            Some('"' | '$' | ESCAPE) => ch = self.next().unwrap_or_default(),
                            Some(_) => {}
                        }
                    }
                    result.push(ch);
                }
            }
        }
    }

    /// `processDollar`, with every variable unset and left as written.
    fn process_dollar(&mut self) -> Result<String, Stop> {
        self.next();
        if self.peek() != Some('{') {
            let name = self.process_name()?;
            return Ok(format!("${name}"));
        }
        self.next();
        match self.peek() {
            None | Some('{' | '}' | ':') => return Err(Stop::Syntax),
            Some(_) => {}
        }
        let name = self.process_name()?;
        let ch = self.next();
        let mut chs: String = ch.map_or('\u{fffd}', |c| c).to_string();
        let modifier = match ch {
            Some('}') => return Ok(format!("${{{name}}}")),
            Some(':') => {
                let after = self.next();
                chs.push(after.unwrap_or('\u{fffd}'));
                // Go falls through to the modifier case whatever follows the `:`.
                Some((after, true))
            }
            Some(c @ ('+' | '-' | '?' | '#' | '%')) => Some((Some(c), false)),
            Some('/') => None,
            _ => return Err(Stop::Syntax),
        };
        match modifier {
            Some((m, null_is_unset)) => {
                let raw = matches!(m, Some('#' | '%'));
                if null_is_unset && raw {
                    return Err(Stop::Syntax);
                }
                let (word, _) = self.process_stop_on(Some('}'), raw)?;
                Ok(format!("${{{name}{chs}{word}}}"))
            }
            None => {
                if self.peek() == Some('/') {
                    self.next();
                }
                let (pattern, _) = self.process_stop_on(Some('/'), true)?;
                let (replacement, _) = self.process_stop_on(Some('}'), true)?;
                Ok(format!("${{{name}/{pattern}/{replacement}}}"))
            }
        }
    }

    /// `processName`. Go reads names by Unicode class; a non-ASCII character where it could
    /// be part of a name is refused rather than classified.
    fn process_name(&mut self) -> Result<String, Stop> {
        let unsure = |ch: char| {
            Stop::Unsure(format!(
                "the name after `$` holds {ch:?}, which this build can't read as buildah does"
            ))
        };
        let mut name = String::new();
        while let Some(ch) = self.peek() {
            if !ch.is_ascii() {
                return Err(unsure(ch));
            }
            if name.is_empty() && ch.is_ascii_digit() {
                while let Some(d) = self.peek() {
                    if !d.is_ascii() {
                        return Err(unsure(d));
                    }
                    if !d.is_ascii_digit() {
                        break;
                    }
                    name.push(d);
                    self.next();
                }
                return Ok(name);
            }
            if name.is_empty() && matches!(ch, '@' | '*' | '#' | '?' | '-' | '$' | '!' | '0') {
                self.next();
                return Ok(ch.to_string());
            }
            if !(ch.is_ascii_alphanumeric() || ch == '_') {
                break;
            }
            name.push(ch);
            self.next();
        }
        Ok(name)
    }

    /// `processPossibleHeredoc`: `<<` and the spaces after it stay in the word.
    fn process_possible_heredoc(&mut self) -> String {
        self.next();
        if self.peek() != Some('<') {
            return "<".to_string();
        }
        self.next();
        let mut out = "<<".to_string();
        while let Some(c) = self.peek().filter(|c| matches!(c, '\t' | '\r' | ' ')) {
            out.push(c);
            self.next();
        }
        out
    }
}

#[cfg(test)]
#[path = "heredoc_tests.rs"]
mod tests;
