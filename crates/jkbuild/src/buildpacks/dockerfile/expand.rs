//! Dockerfile word processing as buildah does it, as far as the build can know the values.
//! buildah runs every argument the scan reads (`FROM`, `ARG`, `ENV`, `ADD`, `COPY --from`,
//! `RUN --mount`) through imagebuilder v1.2.21's `ProcessWord` (`shell_parser.go`) before using
//! it; [`Scope::expand`] ports it: quote removal (`'…'`, `"…"`), `\` escaping the next
//! character (always `\`: buildah's word processing ignores the escape directive), `$NAME`,
//! `${NAME}`, and `${NAME:-word}` / `${NAME:+word}` / `${NAME:?word}`. jkbase passes no
//! `--build-arg`, so an `ARG`'s default is its only value.
//!
//! A variable is **known** (a value, possibly empty), **unset** (certainly has no value), or
//! not in the scope at all. Whether "not in the scope" means unset depends on where the
//! expansion happens: before the first `FROM` nothing else can define it, but inside a stage
//! the base image's own `ENV` can, and the build can't see that. [`Scope::closed`] says which.
use std::collections::HashMap;

/// A variable's state in a [`Scope`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Var {
    /// Has this value.
    Known(String),
    /// Declared (`ARG NAME`) with no default and no global default: no value of its own.
    Unset,
}

/// The variables an expansion can see.
#[derive(Debug, Clone, Default)]
pub(super) struct Scope {
    pub vars: HashMap<String, Var>,
    /// `true` when nothing outside `vars` can define a variable (the global scope, where
    /// `FROM` is expanded); `false` in a stage, where the base image's `ENV` can.
    pub closed: bool,
}

/// Why an expansion has no definite result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Unresolved {
    /// `name` has no value this build can know.
    NoValue(String),
    /// An expansion form this scan doesn't evaluate (`${NAME#x}`, `${NAME%x}`, …).
    Unsupported(String),
    /// Text buildah itself refuses (an unclosed quote, `${NAME-word}` without the `:`).
    Malformed(String),
}

impl std::fmt::Display for Unresolved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unresolved::NoValue(name) => write!(f, "`{name}` has no value this build can know"),
            Unresolved::Unsupported(expr) => {
                write!(f, "`{expr}` is an expansion form the build can't evaluate")
            }
            Unresolved::Malformed(why) => write!(f, "buildah can't read it: {why}"),
        }
    }
}

impl Scope {
    /// The global scope (`ARG`s before the first `FROM`), plus the automatic platform `ARG`s.
    pub fn global() -> Self {
        let mut vars: HashMap<String, Var> = HashMap::new();
        for (name, value) in platform_args() {
            vars.insert(name.to_string(), Var::Known(value));
        }
        Scope { vars, closed: true }
    }

    /// The state of `name`: `None` when it may have a value the build can't see.
    fn lookup(&self, name: &str) -> Option<Option<&str>> {
        match self.vars.get(name) {
            Some(Var::Known(v)) => Some(Some(v.as_str())),
            Some(Var::Unset) if self.closed => Some(None),
            None if self.closed => Some(None),
            _ => None,
        }
    }

    /// `name`'s value, or why there is none. A bare reference to a name with no value is
    /// unresolved even in a closed scope, where buildah would read it as empty: `FROM $BASE`
    /// with no default is a mistake to report, not an image named `""`. (The `${NAME:-word}`
    /// forms can still rely on a closed scope's "no value".) In an open scope even an `ARG`
    /// declared without a value is unresolved: the base image's `ENV` would show through.
    fn value(&self, name: &str) -> Result<&str, Unresolved> {
        match self.lookup(name) {
            Some(Some(v)) => Ok(v),
            _ => Err(Unresolved::NoValue(name.to_string())),
        }
    }

    /// `ProcessWord`: `text` as buildah reads it, every variable expanded.
    pub fn expand(&self, text: &str) -> Result<String, Unresolved> {
        let mut word = Word {
            chars: text.chars().collect(),
            pos: 0,
            scope: self,
            unknown: None,
        };
        let (_, out) = word.process(&[])?;
        match word.unknown {
            Some(e) => Err(e),
            None => Ok(out),
        }
    }
}

/// One `ProcessWord` in progress.
struct Word<'s> {
    chars: Vec<char>,
    pos: usize,
    scope: &'s Scope,
    /// The first value the build can't know. Recorded rather than returned at once, so that
    /// a `${SET:-$UNKNOWN}` whose word buildah never uses doesn't refuse the build.
    unknown: Option<Unresolved>,
}

impl Word<'_> {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn next(&mut self) -> Option<char> {
        let c = self.peek();
        self.pos += 1;
        c
    }

    fn record(&mut self, e: Unresolved) {
        self.unknown.get_or_insert(e);
    }

    /// `processStopOnAny`: up to (and past) one of `stops`, or to the end if `stops` is empty.
    fn process(&mut self, stops: &[char]) -> Result<(Option<char>, String), Unresolved> {
        let mut result = String::new();
        while let Some(ch) = self.peek() {
            if stops.contains(&ch) {
                self.next();
                return Ok((Some(ch), result));
            }
            match ch {
                '\'' => result.push_str(&self.single_quote()?),
                '"' => result.push_str(&self.double_quote()?),
                '$' => result.push_str(&self.dollar()?),
                _ => {
                    self.next();
                    if ch == '\\' {
                        match self.next() {
                            Some(escaped) => result.push(escaped),
                            None => break, // a `\` at the end is dropped
                        }
                    } else {
                        result.push(ch);
                    }
                }
            }
        }
        if !stops.is_empty() {
            return Err(Unresolved::Malformed(format!("no closing {:?}", stops[0])));
        }
        Ok((None, result))
    }

    fn single_quote(&mut self) -> Result<String, Unresolved> {
        self.next();
        let mut out = String::new();
        loop {
            match self.next() {
                Some('\'') => return Ok(out),
                Some(c) => out.push(c),
                None => return Err(Unresolved::Malformed("an unclosed single quote".into())),
            }
        }
    }

    fn double_quote(&mut self) -> Result<String, Unresolved> {
        self.next();
        let mut out = String::new();
        loop {
            match self.peek() {
                Some('"') => {
                    self.next();
                    return Ok(out);
                }
                None => return Err(Unresolved::Malformed("an unclosed double quote".into())),
                Some('$') => out.push_str(&self.dollar()?),
                Some(_) => {
                    let mut ch = self.next().unwrap_or_default();
                    if ch == '\\' {
                        match self.peek() {
                            None => continue,
                            // Only `\"`, `\$` and `\\` escape inside double quotes.
                            Some('"' | '$' | '\\') => ch = self.next().unwrap_or_default(),
                            Some(_) => {}
                        }
                    }
                    out.push(ch);
                }
            }
        }
    }

    /// `processDollar`.
    fn dollar(&mut self) -> Result<String, Unresolved> {
        let start = self.pos;
        self.next();
        if self.peek() != Some('{') {
            let name = self.name()?;
            if name.is_empty() {
                return Ok("$".to_string()); // a lone `$` is literal
            }
            return Ok(self.bare(&name));
        }
        self.next();
        let name = self.name()?;
        let unsupported = |w: &Word<'_>| {
            let expr: String = w.chars[start..].iter().collect();
            Unresolved::Unsupported(expr)
        };
        if name.is_empty() {
            return Err(unsupported(self));
        }
        match self.peek() {
            Some('}') => {
                self.next();
                Ok(self.bare(&name))
            }
            Some(':') => {
                self.next();
                let modifier = self.next();
                // The word is read whatever happens; a value it lacks matters only if used.
                let outer = self.unknown.take();
                let (_, word) = self.process(&['}'])?;
                let word_unknown = std::mem::replace(&mut self.unknown, outer);
                let Some(state) = self.scope.lookup(&name) else {
                    self.record(Unresolved::NoValue(name));
                    return Ok(String::new());
                };
                // buildah reads an unset variable as empty.
                let value = state.unwrap_or("");
                let use_word = match modifier {
                    Some('+') => !value.is_empty(),
                    Some('-' | '?') => value.is_empty(),
                    _ => return Err(unsupported(self)),
                };
                let got = if use_word {
                    if let Some(e) = word_unknown {
                        self.record(e);
                    }
                    word
                } else if modifier == Some('+') {
                    String::new()
                } else {
                    value.to_string()
                };
                if modifier == Some('?') && got.is_empty() {
                    return Err(Unresolved::Malformed(format!(
                        "{name} is not allowed to be unset"
                    )));
                }
                Ok(got)
            }
            Some('#' | '%' | '/') => Err(unsupported(self)),
            _ => Err(Unresolved::Malformed(format!(
                "`{}` needs `:` after the name (`${{{name}:-…}}`)",
                self.chars[start..].iter().collect::<String>()
            ))),
        }
    }

    /// A bare `$NAME` / `${NAME}`: its value, or "" with the reason recorded.
    fn bare(&mut self, name: &str) -> String {
        match self.scope.value(name) {
            Ok(v) => v.to_string(),
            Err(e) => {
                self.record(e);
                String::new()
            }
        }
    }

    /// `processName`: letters, digits and `_`, or a single leading digit. Go classifies by
    /// Unicode; a non-ASCII character here is refused rather than classified.
    fn name(&mut self) -> Result<String, Unresolved> {
        let mut name = String::new();
        while let Some(ch) = self.peek() {
            if !ch.is_ascii() {
                return Err(Unresolved::Unsupported(format!("${name}{ch}")));
            }
            if name.is_empty() && ch.is_ascii_digit() {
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
}

/// The automatic platform `ARG`s a Dockerfile can use without declaring them in the global
/// scope. The build VM builds for its own platform (jkbase passes no `--platform`), so the
/// build and target platforms are the same.
pub(super) fn platform_args() -> [(&'static str, String); 8] {
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    };
    let platform = format!("linux/{arch}");
    [
        ("BUILDPLATFORM", platform.clone()),
        ("BUILDOS", "linux".to_string()),
        ("BUILDARCH", arch.to_string()),
        ("BUILDVARIANT", String::new()),
        ("TARGETPLATFORM", platform),
        ("TARGETOS", "linux".to_string()),
        ("TARGETARCH", arch.to_string()),
        ("TARGETVARIANT", String::new()),
    ]
}

#[cfg(test)]
#[path = "expand_tests.rs"]
mod tests;
