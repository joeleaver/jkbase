//! Reading `buildah build`'s step report, to name the step an error is about.
//!
//! buildah prints a header per step (`STEP 3/7: RUN cargo fetch`, prefixed `[2/3] ` in a
//! multi-stage build), then, with `--layers`, `--> Using cache <id>` for a step it reused or
//! `--> <id>` for one it built. `COMMIT <name>` and the arrow after it belong to the tag of the
//! finished image, not to a step. A `RUN` step can print look-alike lines; that only changes
//! which step its own build's error names.

/// One step as reported: its header line and whether it was built rather than reused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Step {
    /// The header, from its stage prefix (if any) on: `[2/3] STEP 3/7: RUN cargo fetch`.
    pub header: String,
    /// An arrow other than `Using cache` followed it: the step ran.
    pub rebuilt: bool,
}

/// The steps of a build's output, in order. Pure.
pub(super) fn steps(output: &str) -> Vec<Step> {
    let mut steps: Vec<Step> = Vec::new();
    let mut in_step = false;
    for line in output.lines() {
        if let Some(header) = step_header(line) {
            steps.push(Step {
                header: header.to_string(),
                rebuilt: false,
            });
            in_step = true;
        } else if line.starts_with("COMMIT ") {
            in_step = false;
        } else if in_step
            && let Some(arrow) = line.rfind("--> ").map(|at| line[at + 4..].trim_end())
            && !arrow.starts_with("Using cache ")
            && let Some(step) = steps.last_mut()
        {
            step.rebuilt = true;
        }
    }
    steps
}

/// The first step a build ran rather than reused. Pure.
pub(super) fn first_rebuilt(output: &str) -> Option<String> {
    steps(output)
        .into_iter()
        .find(|s| s.rebuilt)
        .map(|s| s.header)
}

/// The last step a build started (the one it was in when it failed or was stopped). Pure.
pub(super) fn last_started(output: &str) -> Option<String> {
    steps(output).pop().map(|s| s.header)
}

/// `line` (trimmed), if it is a step header: `STEP n/m: …`, optionally prefixed `[i/k] `.
fn step_header(line: &str) -> Option<&str> {
    let line = line.trim_end();
    let rest = match line.strip_prefix('[') {
        Some(r) => {
            let (stage, rest) = r.split_once("] ")?;
            if !is_fraction(stage) {
                return None;
            }
            rest
        }
        None => line,
    };
    let (step, _) = rest.strip_prefix("STEP ")?.split_once(": ")?;
    is_fraction(step).then_some(line)
}

/// `n/m`, both whole numbers.
fn is_fraction(text: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    text.split_once('/')
        .is_some_and(|(n, m)| digits(n) && digits(m))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn a_fully_cached_build_rebuilt_nothing() {
        let out = format!(
            "[1/2] STEP 1/3: FROM rust:1 AS deps\n\
             [1/2] STEP 2/3: RUN cargo fetch\n--> Using cache {ID}\n\
             [1/2] STEP 3/3: RUN echo hi\n--> Using cache {ID}\n\
             COMMIT jkbuild-fetch:latest\n--> {ID}\n"
        );
        assert_eq!(first_rebuilt(&out), None);
        assert_eq!(
            last_started(&out).as_deref(),
            Some("[1/2] STEP 3/3: RUN echo hi")
        );
        assert_eq!(steps(&out).len(), 3);
    }

    #[test]
    fn the_first_step_that_ran_is_named() {
        let out = format!(
            "STEP 1/4: FROM alpine\nSTEP 2/4: COPY a b\n--> Using cache {ID}\n\
             STEP 3/4: RUN make\nbuilding...done--> {ID}\nSTEP 4/4: RUN true\n--> {ID}\n"
        );
        assert_eq!(first_rebuilt(&out).as_deref(), Some("STEP 3/4: RUN make"));
    }

    #[test]
    fn a_failed_step_is_the_last_started() {
        let out = "STEP 1/2: FROM alpine\nSTEP 2/2: RUN curl https://x\ncurl: (6) Could not resolve host\n\
                   Error: building at STEP \"RUN curl https://x\": exit status 6\n";
        assert_eq!(
            last_started(out).as_deref(),
            Some("STEP 2/2: RUN curl https://x")
        );
        assert_eq!(first_rebuilt(out), None);
        assert_eq!(last_started("no steps at all"), None);
    }

    #[test]
    fn only_well_formed_headers_count() {
        for line in [
            "STEP x/2: RUN a",
            "[a/b] STEP 1/2: RUN a",
            "STEP 1/2 RUN a",
            "  STEP 1/2: RUN a",
            "[1/2]STEP 1/2: RUN",
        ] {
            assert!(step_header(line).is_none(), "{line}");
        }
        assert_eq!(
            step_header("STEP 10/12: RUN a  "),
            Some("STEP 10/12: RUN a")
        );
    }
}
