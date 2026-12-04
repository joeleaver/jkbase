//! Dockerfile variable substitution, as far as the build can know the values: `$NAME`,
//! `${NAME}`, and the `${NAME:-word}` / `${NAME-word}` / `${NAME:+word}` / `${NAME+word}`
//! forms. jkbase passes no `--build-arg`, so an `ARG`'s default is its only value.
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
}

impl std::fmt::Display for Unresolved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unresolved::NoValue(name) => write!(f, "`{name}` has no value this build can know"),
            Unresolved::Unsupported(expr) => {
                write!(f, "`{expr}` is an expansion form the build can't evaluate")
            }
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
    /// unresolved even in a closed scope, where Docker would read it as empty: `FROM $BASE`
    /// with no default is a mistake to report, not an image named `""`. (The `${NAME-word}`
    /// forms can still rely on a closed scope's "no value".) In an open scope even an `ARG`
    /// declared without a value is unresolved: the base image's `ENV` would show through.
    fn value(&self, name: &str) -> Result<&str, Unresolved> {
        match self.lookup(name) {
            Some(Some(v)) => Ok(v),
            _ => Err(Unresolved::NoValue(name.to_string())),
        }
    }

    /// Expand every variable in `text`; the escape character before `$` makes it literal.
    pub fn expand(&self, text: &str, escape: char) -> Result<String, Unresolved> {
        let mut out = String::new();
        let mut chars = text.char_indices().peekable();
        while let Some((at, c)) = chars.next() {
            if c == escape && chars.peek().is_some_and(|(_, n)| *n == '$') {
                out.push('$');
                chars.next();
                continue;
            }
            if c != '$' {
                out.push(c);
                continue;
            }
            match chars.peek().map(|(_, n)| *n) {
                Some('{') => {
                    let body_start = at + 2;
                    let close = matching_brace(text, body_start)
                        .ok_or_else(|| Unresolved::Unsupported(text[at..].to_string()))?;
                    out.push_str(&self.braced(&text[body_start..close], escape)?);
                    while chars.peek().is_some_and(|(i, _)| *i <= close) {
                        chars.next();
                    }
                }
                Some(n) if n.is_ascii_alphabetic() || n == '_' => {
                    let mut name = String::new();
                    while let Some((_, n)) = chars.peek()
                        && (n.is_ascii_alphanumeric() || *n == '_')
                    {
                        name.push(*n);
                        chars.next();
                    }
                    out.push_str(self.value(&name)?);
                }
                // A lone `$` (end of text, or before a non-name character) is literal.
                _ => out.push('$'),
            }
        }
        Ok(out)
    }

    /// The body of `${…}`.
    fn braced(&self, body: &str, escape: char) -> Result<String, Unresolved> {
        let name_end = body
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(body.len());
        let (name, op) = body.split_at(name_end);
        let unsupported = || Unresolved::Unsupported(format!("${{{body}}}"));
        if name.is_empty() || name.starts_with(|c: char| c.is_ascii_digit()) {
            return Err(unsupported());
        }
        if op.is_empty() {
            return Ok(self.value(name)?.to_string());
        }
        let (colon, rest) = match op.strip_prefix(':') {
            Some(r) => (true, r),
            None => (false, op),
        };
        let (kind, word) = match rest.chars().next() {
            Some(k @ ('-' | '+')) => (k, &rest[1..]),
            _ => return Err(unsupported()),
        };
        let Some(state) = self.lookup(name) else {
            return Err(Unresolved::NoValue(name.to_string()));
        };
        // `:` treats an empty value like no value.
        let has = match state {
            Some(v) => !(colon && v.is_empty()),
            None => false,
        };
        match (kind, has) {
            ('-', true) => Ok(state.unwrap_or_default().to_string()),
            ('+', false) => Ok(String::new()),
            _ => self.expand(word, escape),
        }
    }
}

/// The `}` closing the `${` whose body starts at `from`, allowing nested `${…}` in a word.
fn matching_brace(text: &str, from: usize) -> Option<usize> {
    let mut depth = 1;
    let bytes = text.as_bytes();
    let mut i = from;
    while i < bytes.len() {
        match bytes[i] {
            b'$' if bytes.get(i + 1) == Some(&b'{') => {
                depth += 1;
                i += 1;
            }
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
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
