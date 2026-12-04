//! What the two-phase build needs to know about a Dockerfile before it builds anything
//! (design §4.2 step 1, §4.4): its stages, the external images the build will need (so
//! phase 1 can pull them all while the network is up), and whether any `ADD` fetches a
//! remote source (refused in two-phase mode: buildah re-downloads it to compute the step's
//! cache key, so such a step can never replay offline — spike S1). A single-phase build never
//! scans its Dockerfile.
//!
//! Words are cut and read as buildah reads them ([`super::words`], [`super::expand`]), and
//! variables are substituted with what the build can know: `ARG` defaults (jkbase passes no
//! `--build-arg`), the Dockerfile's own `ENV`s, and the automatic platform `ARG`s.

use super::expand::{Scope, Unresolved, Var};
use super::heredoc::parse_heredoc;
use super::parse::Instruction;
use super::words::{flag_value, json_array, parse_words, split_ws, split_ws_once};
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
                    declare_args(&mut global, &before, ins, escape)?;
                }
                "FROM" => {
                    let stage = parse_from(ins, &stages, &global)?;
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
            let raw: Vec<&str> = match ins.keyword.as_str() {
                "COPY" => flag_value(&ins.flags, "from").into_iter().collect(),
                "RUN" => ins
                    .flags
                    .iter()
                    .filter_map(|f| f.strip_prefix("--mount="))
                    .filter_map(|m| m.split(',').find_map(|kv| kv.strip_prefix("from=")))
                    .collect(),
                _ => Vec::new(),
            };
            for r in raw {
                let value = scope.expand(r).map_err(|e| {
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
    /// source whose value the build can't know (it could be either). Two-phase mode only.
    pub fn reject_remote_add(&self) -> Result<()> {
        for i in 0..self.stages.len() {
            self.walk(i, |ins, scope| {
                if ins.keyword != "ADD" {
                    return Ok(());
                }
                let sources = add_sources(ins)
                    .map_err(|e| anyhow::anyhow!("line {}: `ADD {}`: {e}", ins.line, ins.args))?;
                for source in sources {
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
                    match scope.expand(&source) {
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
            vars: self.inherited_env(i)?,
            closed: false,
        };
        for ins in &self.stages[i].body {
            visit(ins, &scope)?;
            match ins.keyword.as_str() {
                "ARG" => declare_args(&mut scope, &self.global, ins, self.escape)?,
                "ENV" => declare_env(&mut scope, ins, self.escape)?,
                _ => {}
            }
        }
        Ok(())
    }

    /// The `ENV`s stage `i` inherits from its parent stages (not from an image).
    fn inherited_env(&self, i: usize) -> Result<HashMap<String, Var>> {
        let Base::Stage(parent) = self.stages[i].base else {
            return Ok(HashMap::new());
        };
        let mut scope = Scope {
            vars: self.inherited_env(parent)?,
            closed: false,
        };
        let mut args = Scope {
            vars: scope.vars.clone(),
            closed: false,
        };
        for ins in &self.stages[parent].body {
            match ins.keyword.as_str() {
                // ARGs don't carry into a child stage, but the parent's ENVs may use them.
                "ARG" => declare_args(&mut args, &self.global, ins, self.escape)?,
                "ENV" => {
                    declare_env_from(&mut scope, &args, ins, self.escape)?;
                    declare_env(&mut args, ins, self.escape)?;
                }
                _ => {}
            }
        }
        Ok(scope.vars)
    }
}

/// Parse a `FROM [--platform=<p>] <image> [AS <name>]` following the stages `earlier`.
fn parse_from<'a>(ins: &Instruction, earlier: &[Stage<'a>], global: &Scope) -> Result<Stage<'a>> {
    let words = split_ws(&ins.rest);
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
        global.expand(text).map_err(|e| match e {
            Unresolved::NoValue(var) => anyhow::anyhow!(
                "line {}: `FROM {}`: no default for {var}; give the ARG a default before the first FROM",
                ins.line,
                ins.args
            ),
            other => anyhow::anyhow!("line {}: `FROM {}`: the {what}: {other}", ins.line, ins.args),
        })
    };
    let image = expand("image", image)?;
    let platform = flag_value(&ins.flags, "platform")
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

/// A plain variable name: what a name must be for the scan to know which variable a word
/// sets without expanding it.
fn is_plain_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Apply `ARG NAME[=default] …` to `scope`. buildah reads the words with `parseWords`,
/// expands each whole word, then cuts it at its first `=`: a default is the value; a bare
/// `NAME` takes the global default (`global`) or an automatic platform value, else is unset.
/// A default the build can't expand leaves the name unknown to an open scope; a word whose
/// *name* the build can't know is refused (it could be any variable).
fn declare_args(scope: &mut Scope, global: &Scope, ins: &Instruction, escape: char) -> Result<()> {
    for word in parse_words(&ins.rest, escape) {
        let (name, var) = match scope.expand(&word) {
            Ok(expanded) => match expanded.split_once('=') {
                Some((name, value)) => (name.to_string(), Some(Var::Known(value.to_string()))),
                // The global default, which includes the automatic platform `ARG`s.
                None => {
                    let var = match global.vars.get(&expanded) {
                        Some(v @ Var::Known(_)) => v.clone(),
                        _ => Var::Unset,
                    };
                    (expanded, Some(var))
                }
            },
            Err(Unresolved::Malformed(why)) => {
                bail!(
                    "line {}: `ARG {}`: buildah can't read it: {why}",
                    ins.line,
                    ins.args
                )
            }
            Err(e) => match word.split_once('=') {
                Some((name, _)) if is_plain_name(name) => (name.to_string(), None),
                _ => bail!(
                    "line {}: `ARG {}`: the name in {word:?} can't be known ({e})",
                    ins.line,
                    ins.args
                ),
            },
        };
        match var {
            Some(v) => scope.vars.insert(name, v),
            None => scope.vars.remove(&name),
        };
    }
    Ok(())
}

/// Apply `ENV` to `scope`, its values expanded in `scope` itself.
fn declare_env(scope: &mut Scope, ins: &Instruction, escape: char) -> Result<()> {
    let from = scope.clone();
    declare_env_from(scope, &from, ins, escape)
}

/// Apply `ENV NAME=value …` (or the legacy `ENV NAME value`) to `scope`, its values expanded
/// in `from`, split as buildah's `parseNameVal` splits them: the legacy form when the first
/// `parseWords` word has no `=`. A value the build can't expand makes the name unknown; a
/// name it can't expand is refused.
fn declare_env_from(
    scope: &mut Scope,
    from: &Scope,
    ins: &Instruction,
    escape: char,
) -> Result<()> {
    let fail = |why: String| anyhow::anyhow!("line {}: `ENV {}`: {why}", ins.line, ins.args);
    let words = parse_words(&ins.rest, escape);
    let Some(first) = words.first() else {
        return Ok(());
    };
    let pairs: Vec<(String, String)> = if first.contains('=') {
        words
            .iter()
            .map(|w| match w.split_once('=') {
                Some((n, v)) => Ok((n.to_string(), v.to_string())),
                None => Err(fail(format!("{w:?} is not NAME=value"))),
            })
            .collect::<Result<_>>()?
    } else {
        match split_ws_once(&ins.rest) {
            (name, Some(value)) => vec![(name.to_string(), value.to_string())],
            (_, None) => return Err(fail("the legacy form needs a name and a value".into())),
        }
    };
    for (raw_name, raw_value) in pairs {
        let name = from
            .expand(&raw_name)
            .map_err(|e| fail(format!("the name {raw_name:?} can't be known ({e})")))?;
        match from.expand(&raw_value) {
            Ok(v) => scope.vars.insert(name, Var::Known(v)),
            Err(Unresolved::Malformed(why)) => {
                return Err(fail(format!("buildah can't read it: {why}")));
            }
            Err(_) => scope.vars.remove(&name),
        };
    }
    Ok(())
}

/// The sources of an `ADD` (every argument but the destination), unexpanded, as buildah cuts
/// them: the JSON form, or whitespace-separated words (quotes don't group words; each word's
/// quotes and escapes are removed later, by [`Scope::expand`]). A word naming one of the
/// heredocs the instruction opens is inline text, never remote, so it is left out.
pub(super) fn add_sources(ins: &Instruction) -> Result<Vec<String>> {
    let mut words: Vec<String> = match json_array(&ins.rest)? {
        Some(words) => words,
        None => split_ws(&ins.rest)
            .into_iter()
            .map(str::to_string)
            .collect(),
    };
    words.pop(); // the destination
    let is_heredoc = |w: &str| {
        !ins.heredocs.is_empty()
            && matches!(parse_heredoc(w), Ok(Some(h)) if ins.heredocs.iter().any(|d| d.name == h.name))
    };
    words.retain(|w| !is_heredoc(w));
    Ok(words)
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
