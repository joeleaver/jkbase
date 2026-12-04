//! What the two-phase build needs to know about a Dockerfile before it builds anything
//! (design §4.2 step 1, §4.4): its stages, the external images the build will need (so
//! phase 1 can pull them all while the network is up), and whether any `ADD` fetches a
//! remote source (refused in every mode: buildah re-downloads it to compute the step's cache
//! key, so such a step can never replay offline — spike S1).
//!
//! Variables are substituted with what the build can know ([`super::expand`]): `ARG`
//! defaults (jkbase passes no `--build-arg`), the Dockerfile's own `ENV`s, and the automatic
//! platform `ARG`s.

use super::expand::{Scope, Unresolved, Var};
use super::parse::{Instruction, flag_value, split_flags};
use anyhow::{Result, bail};
use std::collections::{BTreeSet, HashMap};

/// One `FROM` and the instructions under it.
#[derive(Debug)]
pub(super) struct Stage<'a> {
    /// The `AS <name>`, lower-cased (buildah matches stage names case-insensitively).
    pub name: Option<String>,
    /// The base: an earlier stage's index, or an image (`None` for `scratch`).
    pub base: Base,
    /// The `FROM --platform=` value, expanded.
    pub platform: Option<String>,
    pub body: Vec<&'a Instruction>,
}

/// What a stage starts from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Base {
    Stage(usize),
    Image(String),
    Scratch,
}

/// An image the build needs from a registry.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct ExternalImage {
    pub reference: String,
    pub platform: Option<String>,
}

/// A parsed Dockerfile, split into stages.
#[derive(Debug)]
pub(super) struct Dockerfile<'a> {
    pub stages: Vec<Stage<'a>>,
    /// The global scope: `ARG`s before the first `FROM`, with the platform `ARG`s.
    pub global: Scope,
    pub escape: char,
}

impl<'a> Dockerfile<'a> {
    /// Split `instructions` into stages, expanding each `FROM` in the global scope. Fails on
    /// a `FROM` whose image the build can't know (`FROM ${BASE}` with no default for `BASE`).
    pub fn new(instructions: &'a [Instruction], escape: char) -> Result<Self> {
        let mut global = Scope::global();
        let mut stages: Vec<Stage<'a>> = Vec::new();
        for ins in instructions {
            match ins.keyword.as_str() {
                "ARG" if stages.is_empty() => {
                    let before = global.clone();
                    declare_args(&mut global, &before, ins, escape);
                }
                "FROM" => {
                    let stage = parse_from(ins, &stages, &global, escape)?;
                    stages.push(stage);
                }
                _ => {
                    if let Some(stage) = stages.last_mut() {
                        stage.body.push(ins);
                    }
                }
            }
        }
        if stages.is_empty() {
            bail!("the Dockerfile has no FROM instruction");
        }
        Ok(Dockerfile {
            stages,
            global,
            escape,
        })
    }

    /// The index of the stage named `name` (case-insensitive).
    pub fn stage_named(&self, name: &str) -> Option<usize> {
        let name = name.to_ascii_lowercase();
        self.stages
            .iter()
            .position(|s| s.name.as_deref() == Some(name.as_str()))
    }

    /// The external images the stages `targets` need, transitively through every `FROM`,
    /// `COPY --from` and `RUN --mount=…,from=` they reach, deduplicated and sorted.
    pub fn external_images(&self, targets: &[usize]) -> Result<Vec<ExternalImage>> {
        let mut needed = BTreeSet::new();
        let mut todo: Vec<usize> = targets.to_vec();
        let mut images = BTreeSet::new();
        while let Some(i) = todo.pop() {
            if !needed.insert(i) {
                continue;
            }
            let stage = &self.stages[i];
            match &stage.base {
                Base::Stage(parent) => todo.push(*parent),
                Base::Image(reference) => {
                    images.insert(ExternalImage {
                        reference: reference.clone(),
                        platform: stage.platform.clone(),
                    });
                }
                Base::Scratch => {}
            }
            for from in self.copy_sources_of(i)? {
                match self.resolve_from(&from, i) {
                    Some(earlier) => todo.push(earlier),
                    None => {
                        images.insert(ExternalImage {
                            reference: from,
                            platform: None,
                        });
                    }
                }
            }
        }
        Ok(images.into_iter().collect())
    }

    /// A `--from` value in stage `at`: an earlier stage (by name or index), or `None` for an
    /// image.
    fn resolve_from(&self, from: &str, at: usize) -> Option<usize> {
        if let Ok(index) = from.parse::<usize>() {
            return (index < at).then_some(index);
        }
        let from = from.to_ascii_lowercase();
        self.stages[..at]
            .iter()
            .position(|s| s.name.as_deref() == Some(from.as_str()))
    }

    /// Every `COPY --from=` and `RUN --mount=…,from=` value in stage `i`, expanded in the
    /// stage's scope.
    fn copy_sources_of(&self, i: usize) -> Result<Vec<String>> {
        let mut refs = Vec::new();
        self.walk(i, |ins, scope| {
            let (flags, _) = split_flags(&ins.args);
            let raw: Vec<&str> = match ins.keyword.as_str() {
                "COPY" => flag_value(&flags, "from").into_iter().collect(),
                "RUN" => flags
                    .iter()
                    .filter_map(|f| f.strip_prefix("--mount="))
                    .filter_map(|m| m.split(',').find_map(|kv| kv.strip_prefix("from=")))
                    .collect(),
                _ => Vec::new(),
            };
            for r in raw {
                let value = scope.expand(r, self.escape).map_err(|e| {
                    anyhow::anyhow!(
                        "line {}: `{} {}`: {e}; give it a default the build can see",
                        ins.line,
                        ins.keyword,
                        ins.args
                    )
                })?;
                refs.push(value);
            }
            Ok(())
        })?;
        Ok(refs)
    }

    /// Refuse a remote `ADD` source (a URL or a git remote) in any stage, and an `ADD`
    /// source whose value the build can't know (it could be either).
    pub fn reject_remote_add(&self) -> Result<()> {
        for i in 0..self.stages.len() {
            self.walk(i, |ins, scope| {
                if ins.keyword != "ADD" {
                    return Ok(());
                }
                for source in add_sources(&ins.args) {
                    let refuse = |why: String| {
                        anyhow::anyhow!(
                            "line {}: `ADD {}`: {why}. A build step's remote download is \
                             re-fetched to compute its cache key, so it can't be reused offline: \
                             download it with `RUN curl …` (in the fetch stage for a two-phase \
                             build), and use COPY for files from the build context",
                            ins.line,
                            ins.args
                        )
                    };
                    match scope.expand(&source, self.escape) {
                        Ok(value) if is_remote(&value) => {
                            return Err(refuse(format!("{value:?} is a remote source")));
                        }
                        Ok(_) => {}
                        Err(e) => {
                            return Err(refuse(format!(
                                "the source {source:?} can't be checked ({e}); it may be remote"
                            )));
                        }
                    }
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    /// Visit stage `i`'s instructions in order, each with the scope it is expanded in: the
    /// `ENV`s inherited from the stage's chain of parent stages, then its own `ARG`/`ENV`s
    /// declared so far. Open: the base image's `ENV` is unknown.
    fn walk(
        &self,
        i: usize,
        mut visit: impl FnMut(&Instruction, &Scope) -> Result<()>,
    ) -> Result<()> {
        let mut scope = Scope {
            vars: self.inherited_env(i),
            closed: false,
        };
        for ins in &self.stages[i].body {
            visit(ins, &scope)?;
            match ins.keyword.as_str() {
                "ARG" => declare_args(&mut scope, &self.global, ins, self.escape),
                "ENV" => declare_env(&mut scope, ins, self.escape),
                _ => {}
            }
        }
        Ok(())
    }

    /// The `ENV`s stage `i` inherits from its parent stages (not from an image).
    fn inherited_env(&self, i: usize) -> HashMap<String, Var> {
        let Base::Stage(parent) = self.stages[i].base else {
            return HashMap::new();
        };
        let mut scope = Scope {
            vars: self.inherited_env(parent),
            closed: false,
        };
        let mut args = Scope {
            vars: scope.vars.clone(),
            closed: false,
        };
        for ins in &self.stages[parent].body {
            match ins.keyword.as_str() {
                // ARGs don't carry into a child stage, but the parent's ENVs may use them.
                "ARG" => declare_args(&mut args, &self.global, ins, self.escape),
                "ENV" => {
                    declare_env_from(&mut scope, &args, ins, self.escape);
                    declare_env(&mut args, ins, self.escape);
                }
                _ => {}
            }
        }
        scope.vars
    }
}

/// Parse a `FROM [--platform=<p>] <image> [AS <name>]` following the stages `earlier`.
fn parse_from<'a>(
    ins: &Instruction,
    earlier: &[Stage<'a>],
    global: &Scope,
    escape: char,
) -> Result<Stage<'a>> {
    let (flags, rest) = split_flags(&ins.args);
    let words: Vec<&str> = rest.split_whitespace().collect();
    let (image, name) = match words.as_slice() {
        [image] => (*image, None),
        [image, as_, name] if as_.eq_ignore_ascii_case("as") => {
            (*image, Some(name.to_ascii_lowercase()))
        }
        _ => bail!(
            "line {}: `FROM {}` is not `FROM [--platform=…] <image> [AS <name>]`",
            ins.line,
            ins.args
        ),
    };
    let expand = |what: &str, text: &str| {
        global.expand(text, escape).map_err(|e| match e {
            Unresolved::NoValue(var) => anyhow::anyhow!(
                "line {}: `FROM {}`: no default for {var}; give the ARG a default before the first FROM",
                ins.line,
                ins.args
            ),
            other => anyhow::anyhow!("line {}: `FROM {}`: the {what} {other}", ins.line, ins.args),
        })
    };
    let image = expand("image", image)?;
    let platform = flag_value(&flags, "platform")
        .map(|p| expand("platform", p))
        .transpose()?
        .filter(|p| !p.is_empty());
    let lower = image.to_ascii_lowercase();
    let base = if let Some(parent) = earlier
        .iter()
        .position(|s| s.name.as_deref() == Some(lower.as_str()))
    {
        Base::Stage(parent)
    } else if lower == "scratch" {
        Base::Scratch
    } else if image.is_empty() {
        bail!("line {}: `FROM {}` names no image", ins.line, ins.args);
    } else {
        Base::Image(image)
    };
    Ok(Stage {
        name,
        base,
        platform,
        body: Vec::new(),
    })
}

/// Apply `ARG NAME[=default] …` to `scope`: a default (expanded in `scope`) is the value; a
/// bare `NAME` takes the global default (`global`) or an automatic platform value, else is
/// unset. A default the build can't expand leaves the name unknown to an open scope.
fn declare_args(scope: &mut Scope, global: &Scope, ins: &Instruction, escape: char) {
    for word in key_values(&ins.args) {
        let (name, value) = match word.split_once('=') {
            Some((n, v)) => (n.to_string(), Some(unquote(v))),
            None => (word.clone(), None),
        };
        let var = match value {
            Some(v) => match scope.expand(&v, escape) {
                Ok(v) => Some(Var::Known(v)),
                Err(_) => None,
            },
            // The global default, which includes the automatic platform `ARG`s.
            None => match global.vars.get(&name) {
                Some(v @ Var::Known(_)) => Some(v.clone()),
                _ => Some(Var::Unset),
            },
        };
        match var {
            Some(v) => scope.vars.insert(name, v),
            None => scope.vars.remove(&name),
        };
    }
}

/// Apply `ENV` to `scope`, its values expanded in `scope` itself.
fn declare_env(scope: &mut Scope, ins: &Instruction, escape: char) {
    let from = scope.clone();
    declare_env_from(scope, &from, ins, escape);
}

/// Apply `ENV NAME=value …` (or the legacy `ENV NAME value`) to `scope`, its values expanded
/// in `from`. A value the build can't expand makes the name unknown.
fn declare_env_from(scope: &mut Scope, from: &Scope, ins: &Instruction, escape: char) {
    let args = ins.args.trim();
    let pairs: Vec<(String, String)> = match args.split_once(char::is_whitespace) {
        Some((name, value)) if !name.contains('=') => {
            vec![(name.to_string(), value.trim().to_string())]
        }
        _ => key_values(args)
            .into_iter()
            .filter_map(|w| w.split_once('=').map(|(n, v)| (n.to_string(), unquote(v))))
            .collect(),
    };
    for (name, value) in pairs {
        match from.expand(&value, escape) {
            Ok(v) => scope.vars.insert(name, Var::Known(v)),
            Err(_) => scope.vars.remove(&name),
        };
    }
}

/// Whitespace-separated words, keeping a quoted value (`A="x y"`) in one word.
fn key_values(args: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    for c in args.chars() {
        match (quote, c) {
            (None, '"' | '\'') => {
                quote = Some(c);
                word.push(c);
            }
            (Some(q), _) if c == q => {
                quote = None;
                word.push(c);
            }
            (None, c) if c.is_whitespace() => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            _ => word.push(c),
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

/// A value without its surrounding quotes.
fn unquote(value: &str) -> String {
    for q in ['"', '\''] {
        if let Some(inner) = value.strip_prefix(q).and_then(|v| v.strip_suffix(q)) {
            return inner.to_string();
        }
    }
    value.to_string()
}

/// The sources of an `ADD` (every argument but the destination), in shell or JSON form. A
/// heredoc source (`<<EOF`) is inline text, never remote, so it is left out.
pub(super) fn add_sources(args: &str) -> Vec<String> {
    let (_, rest) = split_flags(args);
    let mut words: Vec<String> = if rest.starts_with('[') {
        serde_json::from_str::<Vec<String>>(rest).unwrap_or_else(|_| shell_words(rest))
    } else {
        shell_words(rest)
    };
    words.pop(); // the destination
    words.retain(|w| !w.starts_with("<<"));
    words
}

fn shell_words(text: &str) -> Vec<String> {
    key_values(text).iter().map(|w| unquote(w)).collect()
}

/// Whether an `ADD` source is fetched from a remote: a URL (`scheme://…`) or a git remote
/// (`git@host:repo`). Pure.
pub(super) fn is_remote(source: &str) -> bool {
    let s = source.trim();
    if s.starts_with("git@") {
        return true;
    }
    match s.find("://") {
        Some(at) => {
            let scheme = &s[..at];
            !scheme.is_empty()
                && scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        }
        None => false,
    }
}

#[cfg(test)]
#[path = "scan_tests.rs"]
mod tests;
