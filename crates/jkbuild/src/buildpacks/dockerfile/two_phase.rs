//! Two-phase Dockerfile mode (design §4): the `fetch_stage` is built online, inside the
//! network window; the host seals; everything else is built offline on top of it.
//!
//! Phase 1 ([`fetch`], before the seal): pull every external image the fetch stage and the
//! final stage reach, then `buildah build --target <fetch_stage>`, recording its image id.
//!
//! Neither build here passes `--iidfile`: given one, buildah (1.44) stops printing the
//! `--> <id>` line for each step it builds, and those lines are what keeps phase 1's step
//! images from GC (`storage::keep`) and what lets the guard name the step that changed. Each
//! build tags its image instead and the id is read back from the tag ([`tagged_id`]).
//! Both stop at the window's end ([`FetchWindow`]); the host's seal is what really ends the
//! window, and a phase 1 it cut short fails there too.
//!
//! Phase 2 ([`offline`], after the seal is confirmed): the **reuse guard** rebuilds the fetch
//! stage with `--pull=never` and requires the same image id — every step a cache hit, so phase
//! 2 starts from exactly what phase 1 built online — then the whole Dockerfile is built with
//! `--pull=never` and no proxy. A step that needs the network fails, named. Nothing phase 2
//! writes persists: the host captured the cache drive at the seal (N3).

use super::buildah::{self, Buildah, combined, tail};
use super::parse::{self, Parsed};
use super::scan::{Dockerfile, ExternalImage};
use super::storage::{self, Attempt, Store};
use super::{IMAGE_TAG, apply_proxy, build_command, steps, supervise};
use crate::buildpack::{BuildContext, FetchWindow};
use anyhow::{Context, Result, anyhow};
use std::ffi::OsString;
use std::path::Path;
use std::process::Command;

/// The tag phase 1 gives the fetch stage's image (it also keeps it from GC).
const FETCH_TAG: &str = "jkbuild-fetch:latest";
/// The tag the reuse guard gives its offline rebuild of the fetch stage, to read its id. It
/// never persists: phase 2's writes are not captured (N3).
const GUARD_TAG: &str = "jkbuild-guard:latest";
/// Under scratch: the fetch stage's image id, as phase 1 built it.
const FETCH_IID: &str = "fetch-image-id";

/// Read the Dockerfile at `path` for two-phase mode and check what the mode requires before
/// anything is built (design §4.2 step 1, §4.6): every stage parses as buildah parses it, and
/// no `ADD` fetches a remote source (buildah re-downloads one to compute the step's cache key,
/// so phase 2 could never replay it offline — spike S1). A Dockerfile named `*.in` is refused:
/// buildah runs it through the C preprocessor first, so the scan would read different text.
pub(super) fn read(path: &Path) -> Result<Parsed> {
    if path
        .file_name()
        .is_some_and(|n| n.as_encoded_bytes().ends_with(b".in"))
    {
        anyhow::bail!(
            "{}: buildah preprocesses a Dockerfile named `*.in` with cpp, which a two-phase \
             build can't check; rename it, or build without `fetch_stage`",
            path.display()
        );
    }
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let parsed = parse::parse(&text)?;
    Dockerfile::new(&parsed.instructions, parsed.escape)?.reject_remote_add()?;
    Ok(parsed)
}

/// Phase 1: pull, then build the fetch stage, all through the egress proxy and inside the
/// network window. Fails before any network use if `stage` names no stage.
pub(super) fn fetch(
    store: &mut Store,
    ctx: &BuildContext,
    file: &Dockerfile<'_>,
    stage: &str,
    dockerfile: &Path,
) -> Result<()> {
    let target = file.stage_named(stage).ok_or_else(|| {
        anyhow!(
            "fetch_stage `{stage}`: the Dockerfile has no stage named `{stage}` (it must name a \
             `FROM … AS {stage}` stage)"
        )
    })?;
    let images = file.external_images(&[target, file.stages.len() - 1])?;
    let iid = storage::scratch_of(ctx).join(FETCH_IID);
    let window = ctx.fetch_window;
    let until = window.map(|w| w.ends);
    storage::with_recovery(store, ctx, |store| {
        let _ = std::fs::remove_file(&iid);
        for image in &images {
            let what = format!("buildah pull {}", image.reference);
            let run = supervise::run(&what, pull_command(&store.buildah, image, ctx), until)?;
            if run.timed_out {
                return Err(window_exceeded(
                    stage,
                    window,
                    &format!("pulling {}", image.reference),
                ));
            }
            if !run.output.status.success() {
                return Ok(Attempt::Failed {
                    what,
                    out: run.output,
                });
            }
        }
        let mut cmd = build_command(
            &store.buildah,
            dockerfile,
            ctx.app_dir,
            target_flags(stage, FETCH_TAG, false),
        );
        apply_proxy(&mut cmd, ctx);
        let run = storage::run_kept(store, "buildah build", cmd, until)?;
        if run.timed_out {
            let at = steps::last_started(&combined(&run.output)).map_or_else(
                || "before its first step".to_string(),
                |s| format!("at `{s}`"),
            );
            return Err(window_exceeded(stage, window, &at));
        }
        if !run.output.status.success() {
            return Ok(Attempt::Failed {
                what: format!("fetch stage `{stage}` (phase 1, online)"),
                out: run.output,
            });
        }
        let id = tagged_id(&store.buildah, FETCH_TAG)?;
        std::fs::write(&iid, id).with_context(|| format!("writing {}", iid.display()))?;
        Ok(Attempt::Built)
    })
}

/// `buildah build` flags that build `stage` and tag it `tag` (`--pull=never` for an offline
/// build). Never `--iidfile`: see the module docs. Pure.
fn target_flags(stage: &str, tag: &str, offline: bool) -> Vec<OsString> {
    let mut flags: Vec<OsString> = Vec::new();
    if offline {
        flags.push("--pull=never".into());
    }
    flags.extend(["--target".into(), stage.into(), "-t".into(), tag.into()]);
    flags
}

/// The full id of the image `tag` names, as `buildah inspect` reports it.
fn tagged_id(buildah: &Buildah, tag: &str) -> Result<String> {
    let out = buildah.capture(
        "buildah inspect",
        [
            "inspect",
            "--type",
            "image",
            "--format",
            "{{.FromImageID}}",
            tag,
        ],
    )?;
    image_id(&out).with_context(|| format!("reading the image id of {tag}"))
}

/// A full image id (64 lowercase hex digits) from `buildah inspect`'s output. Pure.
fn image_id(out: &str) -> Result<String> {
    let id = out.trim();
    let id = id.strip_prefix("sha256:").unwrap_or(id);
    if id.len() == 64 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        Ok(id.to_string())
    } else {
        Err(anyhow!("`{id}` is not an image id"))
    }
}

/// `buildah pull` for one image, through the proxy. A digest-pinned reference is pulled only
/// if missing (the cache already holds exactly it); a tag is re-resolved, as a plain build
/// would.
fn pull_command(buildah: &Buildah, image: &ExternalImage, ctx: &BuildContext) -> Command {
    let mut cmd = buildah.cmd();
    let policy = if image.reference.contains("@sha256:") {
        "missing"
    } else {
        "always"
    };
    cmd.arg("pull").arg("--policy").arg(policy);
    if let Some(platform) = &image.platform {
        cmd.arg("--platform").arg(platform);
    }
    cmd.arg(&image.reference);
    apply_proxy(&mut cmd, ctx);
    cmd
}

/// The error for a phase 1 the window's end stopped.
fn window_exceeded(stage: &str, window: Option<FetchWindow>, at: &str) -> anyhow::Error {
    let secs = window.map_or_else(
        || "network".to_string(),
        |w| format!("{} s network", w.secs),
    );
    anyhow!(
        "fetch stage `{stage}` exceeded the {secs} window ({at}); move slow steps out of the \
         fetch stage, or split them so a later deploy reuses what finished"
    )
}

/// Phase 2: the reuse guard, then the whole Dockerfile, offline. Leaves the image tagged
/// [`IMAGE_TAG`] for `compile` to mount.
pub(super) fn offline(
    buildah: &Buildah,
    ctx: &BuildContext,
    stage: &str,
    dockerfile: &Path,
) -> Result<()> {
    let scratch = storage::scratch_of(ctx);
    let fetched = std::fs::read_to_string(scratch.join(FETCH_IID))
        .context("reading the fetch stage's image id (phase 1 recorded none)")?;
    let guard = buildah::output(
        "buildah build (reuse guard)",
        build_command(
            buildah,
            dockerfile,
            ctx.app_dir,
            target_flags(stage, GUARD_TAG, true),
        ),
    )?;
    // Only a guard that succeeded tagged an image; a stale tag must not be read as its result.
    let rebuilt = if guard.status.success() {
        Some(tagged_id(buildah, GUARD_TAG)?)
    } else {
        None
    };
    reuse_verdict(stage, &fetched, rebuilt.as_deref(), &guard)?;

    let out = buildah::output(
        "buildah build (phase 2)",
        build_command(
            buildah,
            dockerfile,
            ctx.app_dir,
            ["--pull=never".into(), "-t".into(), IMAGE_TAG.into()],
        ),
    )?;
    if out.status.success() {
        return Ok(());
    }
    let at = steps::last_started(&combined(&out)).map_or_else(
        || "before its first step".to_string(),
        |s| format!("at `{s}`"),
    );
    Err(anyhow!(
        "phase 2 (offline) failed {at}: the network is sealed after the fetch stage `{stage}`, \
         so a step that downloads anything belongs in that stage. buildah ({}) printed:\n{}",
        out.status,
        tail(&out)
    ))
}

/// Whether the guard's offline rebuild of the fetch stage (`guard`, whose image id is
/// `rebuilt`) reproduced phase 1's image `fetched`. Pure.
fn reuse_verdict(
    stage: &str,
    fetched: &str,
    rebuilt: Option<&str>,
    guard: &std::process::Output,
) -> Result<()> {
    let fetched = fetched.trim();
    let same = !fetched.is_empty() && rebuilt.map(str::trim) == Some(fetched);
    if guard.status.success() && same {
        return Ok(());
    }
    let report = combined(guard);
    let why = match (steps::first_rebuilt(&report), guard.status.success()) {
        (Some(step), _) => format!("`{step}` changed between phases"),
        (None, false) => match steps::last_started(&report) {
            Some(step) => format!("it failed at `{step}`"),
            None => "it failed".to_string(),
        },
        (None, true) => "it produced a different image".to_string(),
    };
    Err(anyhow!(
        "the fetch stage `{stage}` would rebuild offline ({why}), so phase 2 can't start from \
         what phase 1 built online: every fetch-stage step must be reproducible from its \
         inputs. The offline rebuild printed:\n{}",
        tail(guard)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;
    use std::process::{ExitStatus, Output};

    fn guard(code: i32, stderr: &str) -> Output {
        Output {
            status: ExitStatus::from_raw(code << 8),
            stdout: Vec::new(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    const ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn builds_tag_their_image_and_never_write_an_iidfile() {
        // buildah prints no `--> <id>` step lines when given `--iidfile`, which would leave
        // phase 1's step images unkept and the guard unable to name a changed step.
        let online = target_flags("deps", FETCH_TAG, false);
        assert_eq!(online, ["--target", "deps", "-t", FETCH_TAG]);
        let offline = target_flags("deps", GUARD_TAG, true);
        assert_eq!(
            offline,
            ["--pull=never", "--target", "deps", "-t", GUARD_TAG]
        );
        assert!(
            online
                .iter()
                .chain(&offline)
                .all(|f| !f.to_string_lossy().contains("iidfile"))
        );
    }

    #[test]
    fn an_image_id_is_read_from_inspect() {
        assert_eq!(image_id(ID).unwrap(), ID);
        assert_eq!(image_id(&format!("{ID}\n")).unwrap(), ID);
        assert_eq!(image_id(&format!("sha256:{ID}")).unwrap(), ID);
        for bad in [
            "",
            "0123456789ab",
            &ID.to_uppercase(),
            &format!("{ID}0"),
            "image not known",
        ] {
            assert!(image_id(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_same_image_passes_the_guard() {
        let cached =
            format!("STEP 1/2: FROM rust\nSTEP 2/2: RUN cargo fetch\n--> Using cache {ID}\n");
        let id = format!("sha256:{ID}");
        assert!(reuse_verdict("deps", &format!("{id}\n"), Some(&id), &guard(0, &cached)).is_ok());
    }

    #[test]
    fn a_rebuilt_step_is_named() {
        let report = format!(
            "STEP 1/3: FROM rust\nSTEP 2/3: COPY Cargo.lock .\n--> Using cache {ID}\n\
             STEP 3/3: RUN cargo fetch\n--> {ID}\n"
        );
        let err = reuse_verdict("deps", "sha256:a", Some("sha256:b"), &guard(0, &report))
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("the fetch stage `deps` would rebuild offline (`STEP 3/3: RUN cargo fetch` changed between phases)"),
            "{err}"
        );
    }

    #[test]
    fn a_guard_that_fails_offline_names_its_step() {
        let report = "STEP 1/2: FROM rust\nSTEP 2/2: RUN cargo fetch\nerror: failed to resolve\n";
        let err = reuse_verdict("deps", "sha256:a", None, &guard(1, report)).unwrap_err();
        let err = format!("{err}");
        assert!(
            err.contains("(it failed at `STEP 2/2: RUN cargo fetch`)"),
            "{err}"
        );
        assert!(
            err.contains("error: failed to resolve"),
            "the tail is kept: {err}"
        );
    }

    #[test]
    fn no_recorded_image_never_passes() {
        let ok = guard(0, "");
        assert!(reuse_verdict("deps", "", Some(""), &ok).is_err());
        assert!(reuse_verdict("deps", "sha256:a", None, &ok).is_err());
        let err = reuse_verdict("deps", "sha256:a", Some("sha256:b"), &ok).unwrap_err();
        assert!(
            err.to_string().contains("it produced a different image"),
            "{err}"
        );
    }

    #[test]
    fn the_window_message_names_the_stage_and_length() {
        let w = FetchWindow {
            ends: std::time::Instant::now(),
            secs: 600,
        };
        let err = window_exceeded("deps", Some(w), "at `STEP 2/5: RUN cargo install x`");
        assert_eq!(
            err.to_string(),
            "fetch stage `deps` exceeded the 600 s network window (at `STEP 2/5: RUN cargo \
             install x`); move slow steps out of the fetch stage, or split them so a later \
             deploy reuses what finished"
        );
    }

    #[test]
    fn pinned_images_are_pulled_only_if_missing() {
        let b = Buildah::new("/root".into(), Path::new("/scratch"));
        let ctx_dir = Path::new("/w");
        let ctx = BuildContext {
            app_dir: ctx_dir,
            workspace_root: ctx_dir,
            layers_dir: ctx_dir,
            cache_dir: ctx_dir,
            env: crate::env::BuildEnv::new(),
            proxy: Some("http://10.0.0.1:3128".into()),
            dockerfile: None,
            fetch_stage: Some("deps".into()),
            fetch_window: None,
            cache_forfeited: false,
            compile_cache: None,
        };
        let args = |image: ExternalImage| -> Vec<String> {
            pull_command(&b, &image, &ctx)
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .skip_while(|a| a != "pull")
                .collect()
        };
        let pinned = format!("alpine@sha256:{ID}");
        assert_eq!(
            args(ExternalImage {
                reference: pinned.clone(),
                platform: None
            }),
            ["pull", "--policy", "missing", pinned.as_str()]
        );
        assert_eq!(
            args(ExternalImage {
                reference: "rust:1".into(),
                platform: Some("linux/arm64".into())
            }),
            [
                "pull",
                "--policy",
                "always",
                "--platform",
                "linux/arm64",
                "rust:1"
            ]
        );
        let cmd = pull_command(
            &b,
            &ExternalImage {
                reference: "a".into(),
                platform: None,
            },
            &ctx,
        );
        let proxy = std::ffi::OsStr::new("http://10.0.0.1:3128");
        assert!(
            cmd.get_envs()
                .any(|(k, v)| k == "HTTPS_PROXY" && v == Some(proxy))
        );
    }
}
