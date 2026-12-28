//! `jkbase deploy` — server-side build + deploy.
//!
//! The platform builds, not the laptop: this tars the project **source** (no
//! `docker`/`cargo` locally), POSTs it to the build funnel, and streams the
//! resulting build job until the deployment goes live. One build VM is fanned
//! out per server/function server-side (design §12).

use anyhow::{Context, Result};
use clap::Args;
use flate2::Compression;
use flate2::write::GzEncoder;
use jkbase_common::config::ProjectConfig;
use jkbase_common::source_globs::DeployIgnore;
use serde::Deserialize;
use std::path::Path;
use std::time::{Duration, Instant};

#[derive(Args)]
pub struct DeployArgs {
    /// Target project (inferred from jkbase.toml if not specified)
    #[arg(long)]
    project: Option<String>,

    /// Platform API URL
    #[arg(long, default_value = "https://api.jkbase.app")]
    api: String,

    /// Output as JSON
    #[arg(long)]
    json: bool,

    /// Build every target from scratch, even ones whose inputs are unchanged since an
    /// earlier build (by default those reuse that build's artifact)
    #[arg(long)]
    rebuild: bool,

    /// Build cold: everything --rebuild does, and each target's persistent build cache
    /// (dependency caches, a Dockerfile's layer cache) is deleted before it builds
    #[arg(long)]
    no_cache: bool,
}

/// The build endpoint's query string for the cache flags (`--no-cache` implies a rebuild
/// server-side, so it is sent on its own).
fn build_query(rebuild: bool, no_cache: bool) -> &'static str {
    match (rebuild, no_cache) {
        (_, true) => "?no_cache=true",
        (true, false) => "?rebuild=true",
        (false, false) => "",
    }
}

#[derive(Deserialize)]
struct BuildStarted {
    build_id: u64,
    /// Whether the server runs this build cold. Absent from a server that predates
    /// `--no-cache`, which ignores the flag.
    #[serde(default)]
    no_cache: Option<bool>,
}

/// The warning for a `--no-cache` the server didn't take (it predates the flag), if any.
fn no_cache_ignored(asked: bool, started: &BuildStarted) -> Option<&'static str> {
    (asked && started.no_cache != Some(true)).then_some(
        "warning: this server predates --no-cache and ignored it; the build reuses earlier \
         artifacts and caches as usual",
    )
}

#[derive(Deserialize)]
struct BuildStatus {
    phase: String,
    #[serde(default)]
    targets: Vec<TargetStatus>,
    #[serde(default)]
    log_tail: String,
    #[serde(default)]
    deployed_version: Option<u64>,
    #[serde(default)]
    error: Option<String>,
    /// The wall-clock cap each of this build's VMs runs under (the server default, or the
    /// project's admin-set timeout). Absent from servers that predate it.
    #[serde(default)]
    build_timeout_secs: Option<u64>,
    /// What to know about a build that succeeded anyway (e.g. its layer caches were dropped to
    /// fit the storage quota). Absent from servers that predate it.
    #[serde(default)]
    notes: Vec<String>,
}

#[derive(Deserialize)]
struct TargetStatus {
    name: String,
    kind: String,
    phase: String,
    #[serde(default)]
    detail: Option<String>,
    #[serde(default)]
    cache_hit: bool,
}

#[derive(Deserialize)]
struct ErrorResponse {
    error: String,
}

/// Directories never shipped as source — build outputs and VCS metadata.
const EXCLUDED_DIRS: &[&str] = &["node_modules", ".git", "target"];

pub async fn run(args: DeployArgs) -> Result<()> {
    let (config, config_path) = ProjectConfig::find_and_load()?;
    let project_dir = config_path.parent().unwrap();

    let project_name = args
        .project
        .or_else(|| config.project.as_ref()?.name.clone())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "no project specified — use --project or set project.name in jkbase.toml"
            )
        })?;
    let project_id = slug(&project_name);

    let ignore = DeployIgnore::new(config.project.as_ref().map_or(&[][..], |p| p.ignore.as_slice()))?;
    println!("Packaging source...");
    let tarball = tar_source(project_dir, &ignore).context("failed to package source")?;
    println!("  {} bytes compressed", tarball.len());

    let token = crate::credentials::load_token()?.ok_or_else(|| {
        anyhow::anyhow!("not authenticated — run `jkbase init` or `jkbase login` first")
    })?;
    let client = crate::credentials::authenticated_client(&token);

    // Kick off the server-side build.
    let url = format!(
        "{}/projects/{}/build{}",
        args.api,
        project_id,
        build_query(args.rebuild, args.no_cache)
    );
    println!("Building '{project_name}' on the platform...");
    let resp = client
        .post(&url)
        .header("Content-Type", "application/gzip")
        .body(tarball)
        .send()
        .await
        .context("failed to connect to platform API")?;

    if !resp.status().is_success() {
        let status = resp.status();
        let err: ErrorResponse = resp.json().await.unwrap_or(ErrorResponse {
            error: "unknown error".to_string(),
        });
        anyhow::bail!("build request failed ({status}): {}", err.error);
    }
    let started: BuildStarted = resp.json().await.context("parse build response")?;
    if let Some(warning) = no_cache_ignored(args.no_cache, &started) {
        eprintln!("{warning}");
    }

    // Stream the build job to completion.
    let status_url = format!(
        "{}/projects/{}/builds/{}",
        args.api, project_id, started.build_id
    );
    // Poll for as long as the build may really run (see `poll_deadline`), then bail rather
    // than poll forever (e.g. if the server restarted mid-build).
    let started = Instant::now();
    let mut deadline = started + LEGACY_POLL_WINDOW;
    let mut progressed_at = started;
    let mut last_fingerprint = String::new();
    loop {
        if Instant::now() > deadline {
            anyhow::bail!(
                "build did not finish within {} minutes; the server may have restarted — \
                 re-run `jkbase deploy` or check the build status later",
                started.elapsed().as_secs() / 60
            );
        }
        let resp = client
            .get(&status_url)
            .send()
            .await
            .context("failed to poll build status")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let err: ErrorResponse = resp.json().await.unwrap_or(ErrorResponse {
                error: "unknown error".to_string(),
            });
            anyhow::bail!("build status check failed ({status}): {}", err.error);
        }
        let status: BuildStatus = resp.json().await.context("parse build status")?;

        // Print per-target transitions as they change.
        let fingerprint = status
            .targets
            .iter()
            .map(|t| format!("{}:{}:{}:{}:{}", t.kind, t.name, t.phase, t.cache_hit, t.detail.is_some()))
            .collect::<Vec<_>>()
            .join(",");
        if fingerprint != last_fingerprint {
            for t in &status.targets {
                let reused = if t.cache_hit { " (reused — inputs unchanged)" } else { "" };
                println!("  [{}] {} — {}{reused}", t.kind, t.name, t.phase);
                // A succeeded target's detail is advice (how to make the next deploy reuse it);
                // on a failure it's the error, printed with the failure block below.
                if t.phase == "succeeded"
                    && let Some(note) = t.detail.as_deref()
                {
                    println!("      note: {note}");
                }
            }
            last_fingerprint = fingerprint;
            progressed_at = Instant::now();
        }
        deadline = poll_deadline(deadline, progressed_at, status.build_timeout_secs);

        match status.phase.as_str() {
            "succeeded" => {
                let version = status.deployed_version.unwrap_or(0);
                if args.json {
                    println!(
                        "{}",
                        serde_json::json!({ "project_id": project_id, "version": version })
                    );
                } else {
                    for note in &status.notes {
                        println!("  note: {note}");
                    }
                    println!("Deployed {project_id} v{version} successfully");
                }
                return Ok(());
            }
            "failed" => {
                for t in &status.targets {
                    if t.phase == "failed" {
                        println!(
                            "  [{}] {} FAILED: {}",
                            t.kind,
                            t.name,
                            t.detail.as_deref().unwrap_or("(no detail)")
                        );
                    }
                }
                if !status.log_tail.trim().is_empty() {
                    println!("--- build log ---\n{}", status.log_tail.trim_end());
                }
                anyhow::bail!(
                    "build failed: {}",
                    status.error.as_deref().unwrap_or("unknown error")
                );
            }
            _ => tokio::time::sleep(Duration::from_secs(2)).await,
        }
    }
}

/// Tar+gzip the project source tree, paths relative to `project_dir`, excluding
/// build/VCS dirs and `[project] ignore` paths (so those never leave this machine; the
/// host re-applies the list on intake). Keeps `jkbase.toml` + `Dockerfile` + all other
/// source — the platform reads the manifest and builds each target from its declared subdir.
/// How long a server that doesn't report its build timeout is polled: today's fixed window.
const LEGACY_POLL_WINDOW: Duration = Duration::from_secs(720);
/// Slack past a build VM's timeout: boot, artifact collection and activation run outside it.
const POLL_MARGIN: Duration = Duration::from_secs(300);

/// The longest build-VM timeout a server can set (its `BUILD_TIMEOUT_SECS_MAX`). A reported
/// value above it is clamped: the server's response is not trusted to keep the CLI polling
/// (or overflow an `Instant`) for longer than any build can run.
const MAX_BUILD_TIMEOUT: Duration = Duration::from_secs(3600);

/// When to stop polling. A server that reports the build-VM timeout is polled until that
/// timeout (clamped to [`MAX_BUILD_TIMEOUT`], plus [`POLL_MARGIN`]) after the build last
/// progressed — a target that starts late, queued for memory or behind another wave, pushes it
/// out. The deadline never moves earlier, and an old server (no timeout reported) keeps the
/// fixed [`LEGACY_POLL_WINDOW`], as does an `Instant` that can't be advanced that far.
fn poll_deadline(current: Instant, progressed_at: Instant, vm_timeout_secs: Option<u64>) -> Instant {
    let Some(secs) = vm_timeout_secs else {
        return current;
    };
    let vm_timeout = Duration::from_secs(secs).min(MAX_BUILD_TIMEOUT);
    match progressed_at.checked_add(vm_timeout + POLL_MARGIN) {
        Some(deadline) => current.max(deadline),
        None => current,
    }
}

fn tar_source(project_dir: &Path, ignore: &DeployIgnore) -> Result<Vec<u8>> {
    let enc = GzEncoder::new(Vec::new(), Compression::fast());
    let mut tar = tar::Builder::new(enc);
    append_source(&mut tar, project_dir, project_dir, ignore)?;
    let enc = tar.into_inner()?;
    Ok(enc.finish()?)
}

fn append_source(
    tar: &mut tar::Builder<GzEncoder<Vec<u8>>>,
    root: &Path,
    dir: &Path,
    ignore: &DeployIgnore,
) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let ft = entry.file_type()?;
        let rel = path.strip_prefix(root)?;
        if ignore.ignored(&rel.to_string_lossy()) {
            continue;
        }
        if ft.is_symlink() {
            // Preserve symlinks AS symlinks. Skipping them silently dropped any
            // symlink in the source (so it never reached the build/deploy — symlinks
            // "didn't survive"); the server's untar already recreates them. Store the
            // literal target; the build/runtime resolves it.
            let target = std::fs::read_link(&path)?;
            let mut header = tar::Header::new_gnu();
            if let Ok(meta) = std::fs::symlink_metadata(&path) {
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                header.set_mtime(mtime);
            }
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_mode(0o777);
            header.set_size(0);
            tar.append_link(&mut header, rel, &target)?;
        } else if ft.is_dir() {
            if EXCLUDED_DIRS.contains(&name_str.as_ref()) {
                continue;
            }
            append_source(tar, root, &path, ignore)?;
        } else if ft.is_file() {
            tar.append_path_with_name(&path, rel)?;
        }
    }
    Ok(())
}

fn slug(name: &str) -> String {
    name.to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_flags_map_to_the_build_query() {
        assert_eq!(build_query(false, false), "");
        assert_eq!(build_query(true, false), "?rebuild=true");
        assert_eq!(build_query(false, true), "?no_cache=true");
        assert_eq!(
            build_query(true, true),
            "?no_cache=true",
            "no_cache implies a rebuild"
        );
    }

    #[test]
    fn a_no_cache_the_server_ignored_is_warned_about() {
        let started = |body: &str| serde_json::from_str::<BuildStarted>(body).unwrap();
        let old = started(r#"{"build_id":1,"project_id":"p"}"#);
        assert!(no_cache_ignored(true, &old).is_some(), "an old server drops the flag");
        assert_eq!(no_cache_ignored(false, &old), None);
        let new = started(r#"{"build_id":1,"project_id":"p","no_cache":true}"#);
        assert_eq!(no_cache_ignored(true, &new), None);
        let dropped = started(r#"{"build_id":1,"project_id":"p","no_cache":false}"#);
        assert!(no_cache_ignored(true, &dropped).is_some());
    }

    #[test]
    fn poll_deadline_follows_the_reported_build_timeout() {
        let t0 = Instant::now();
        let legacy = t0 + LEGACY_POLL_WINDOW;
        // An old server: the fixed window, however the build progresses.
        assert_eq!(poll_deadline(legacy, t0 + Duration::from_secs(600), None), legacy);
        // The default 1800 s VM outlasts the old 720 s window; an admin-set hour more so.
        assert_eq!(poll_deadline(legacy, t0, Some(1800)), t0 + Duration::from_secs(2100));
        let long = poll_deadline(legacy, t0, Some(3600));
        assert_eq!(long, t0 + Duration::from_secs(3900));
        // A later target start extends it; an earlier one never shortens it.
        let later = t0 + Duration::from_secs(1000);
        assert_eq!(poll_deadline(long, later, Some(3600)), later + Duration::from_secs(3900));
        assert_eq!(poll_deadline(long, t0, Some(900)), long);
        // A hostile or broken server can't keep the CLI polling past the longest build: a
        // reported timeout above the cap is the cap, and u64::MAX neither panics nor wraps.
        let capped = t0 + Duration::from_secs(3900);
        assert_eq!(poll_deadline(legacy, t0, Some(86_400)), capped);
        assert_eq!(poll_deadline(legacy, t0, Some(u64::MAX)), capped);
        // An `Instant` that can't be advanced that far keeps the deadline it had.
        let mut edge = t0;
        let mut step = Duration::from_secs(u64::MAX / 2);
        while step >= Duration::from_secs(1) {
            match edge.checked_add(step) {
                Some(next) => edge = next,
                None => step /= 2,
            }
        }
        assert_eq!(poll_deadline(legacy, edge, Some(900)), legacy);
    }

    #[test]
    fn build_status_reads_the_timeout_and_tolerates_old_servers() {
        let new: BuildStatus =
            serde_json::from_str(r#"{"phase":"building","build_timeout_secs":3600}"#).unwrap();
        assert_eq!(new.build_timeout_secs, Some(3600));
        let old: BuildStatus = serde_json::from_str(r#"{"phase":"building"}"#).unwrap();
        assert_eq!(old.build_timeout_secs, None);
    }

    #[cfg(unix)]
    #[test]
    fn tar_source_preserves_symlinks() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let src = std::env::temp_dir().join(format!("jkb-tarsym-src-{nanos}"));
        let out = std::env::temp_dir().join(format!("jkb-tarsym-out-{nanos}"));
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("real.txt"), b"hello").unwrap();
        // A same-dir symlink and a relative (../) symlink — both must survive.
        std::os::unix::fs::symlink("real.txt", src.join("link.txt")).unwrap();
        std::os::unix::fs::symlink("../real.txt", src.join("sub").join("up.txt")).unwrap();

        let tarball = tar_source(&src, &DeployIgnore::new(&[]).unwrap()).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        let dec = flate2::read::GzDecoder::new(&tarball[..]);
        tar::Archive::new(dec).unpack(&out).unwrap();

        assert!(
            std::fs::symlink_metadata(out.join("link.txt"))
                .unwrap()
                .file_type()
                .is_symlink(),
            "link.txt should round-trip as a symlink, not be dropped"
        );
        assert_eq!(
            std::fs::read_link(out.join("link.txt")).unwrap(),
            Path::new("real.txt")
        );
        assert_eq!(
            std::fs::read_link(out.join("sub").join("up.txt")).unwrap(),
            Path::new("../real.txt")
        );
        assert_eq!(std::fs::read(out.join("real.txt")).unwrap(), b"hello");

        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&out);
    }

    #[test]
    fn tar_source_leaves_out_ignored_paths() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let src = std::env::temp_dir().join(format!("jkb-tarign-src-{nanos}"));
        std::fs::create_dir_all(src.join("data/raw")).unwrap();
        std::fs::create_dir_all(src.join("src")).unwrap();
        std::fs::write(src.join("jkbase.toml"), b"").unwrap();
        std::fs::write(src.join(".env"), b"SECRET=1").unwrap();
        std::fs::write(src.join("data/raw/big.bin"), b"x").unwrap();
        std::fs::write(src.join("src/main.rs"), b"x").unwrap();
        std::fs::write(src.join("src/debug.log"), b"x").unwrap();

        let ignore = DeployIgnore::new(
            &[".env", "data", "**/*.log", "*.toml"].map(String::from),
        )
        .unwrap();
        let tarball = tar_source(&src, &ignore).unwrap();
        let dec = flate2::read::GzDecoder::new(&tarball[..]);
        let mut names: Vec<String> = tar::Archive::new(dec)
            .entries()
            .unwrap()
            .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["jkbase.toml", "src/main.rs"]);

        let _ = std::fs::remove_dir_all(&src);
    }
}
