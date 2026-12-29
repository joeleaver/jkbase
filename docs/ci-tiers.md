# Branches, CI tiers, promotion and releases

How work lands in jkbase. Read before changing CI (`.github/workflows/`), branch protection or the
release steps. `.github/workflows/ci.yml` is the source of truth for what each tier runs; this doc
says why and how the pieces fit.

## Branches

- **`develop` is the default branch.** Every PR targets it, and every new branch or worktree starts
  from `origin/develop`. A PR merges once it has a fresh-agent review and its per-PR checks are green.
- **`main` is what prod runs.** `tools/deploy-server.sh` does `git pull --ff-only` in the prod
  checkout, which tracks `main`. Nothing but promotion moves `main`.
- **Promotion** fast-forwards `main` to a `develop` commit whose landing run passed, and only the
  Promote workflow (`.github/workflows/promote.yml`) can do it:

  ```bash
  sha=$(gh run list --workflow CI --branch develop --event push --status success --limit 1 --json headSha --jq '.[0].headSha')
  [ -n "$sha" ] && gh workflow run promote.yml --ref develop -f sha="$sha"    # then: gh run watch
  ```

  (`sha` is the newest develop commit with a green landing run; empty means none yet.) The workflow
  checks the commit is on `develop` and fast-forwards `main`, and that a push run of `ci.yml` on
  `develop` for that exact commit has a successful `landing-gate` job, then pushes it with the
  promote deploy key. Nobody can `git push` to `main`,
  admins included. Promote whenever `develop` is green with something worth shipping, at least daily
  while work lands, and before every release or prod deploy. The jkbase master session owns
  watching `develop` and promoting. If merges arrive faster than a landing run, each run is cancelled
  by the next and nothing becomes promotable: hold merges briefly to let one run finish.

## Tiers

| Tier | When | What runs | Required where |
|---|---|---|---|
| **Per PR** | every `pull_request` | `build-test-lint`: workspace clippy (`-D warnings`), `cargo check -p jkbase-server` without test-support, the I-2/I-3 invariant gates, and the tests of the crates the PR changes, **not of the crates depending on them** (feature-gated substrate backends only when `jkbase-substrate` is selected). `js-sdk`: SigV4 cross-validation. `tools`: rhypedb cover guard, scope-selection tests, bridge egress netns test, the backup watcher under real systemd (`backup-watch-systemd-255`, not required: the same on Ubuntu 24.04). | `develop`: `build-test-lint`, `js-sdk`, `tools` |
| **Per landing** | every push to `develop` | All of the above with `cargo test --workspace` and every substrate backend, then `landing-gate` (needs all four green, `build-test-lint` standing for its parts) posts the `landing` status. Superseded runs are cancelled (`concurrency`), so one run covers a burst of merges. | `main`: Promote requires the run's `landing-gate` success; the ruleset requires the `landing` status |
| **Per release** | by hand, before a CLI release | `Release CLI` (`.github/workflows/release.yml`) on `main` via `workflow_dispatch`: all five targets including macOS, plus the installer tests. PRs touching the CLI run its Linux/Windows subset (path-filtered, so it is never a required check). | before tagging `cli-v*` |

**How `build-test-lint` is built** (since 2026-12-29). The check itself is a gate over parallel jobs;
none of them is required by name, so they may be split or renamed without touching a ruleset:

- `scope` runs the test selection below.
- `lint`: clippy, the check without test-support, the I-2/I-3 gates, and every crate's doctests
  (nextest runs none).
- `substrate`, when selected: the feature-gated backends, and the trybuild test, which needs cargo.
- `tests-build` compiles the selected tests once into a `cargo nextest` archive; `tools/ci/parts.py`
  picks 1 to 5 parts, one per 100 tests.
- `tests (k)` runs every n-th test of that archive. nextest is pinned with its checksum in
  `.github/actions/nextest`.
- `build-test-lint` runs `tools/ci/gate.py` with `if: always()`: green only if each job above
  succeeded, or was skipped because `scope` said so. A new part goes in its `needs` **and** in
  gate.py's `JOBS`; the gate refuses a list that differs.

Rules for tests that follow from this: each test is a process of its own, up to four at a time on one
machine, so a lock in a `static` keeps no two tests apart, and names in the temp directory need the
process id. A test that runs cargo itself can't run from the archive (the trybuild test is
the only one). There are no retries: a test that fails now and then gets its cause fixed.

The slowest tests spent their time in dependencies built without optimisation; the root `Cargo.toml`
builds those at `opt-level = 3` in dev and test builds. When a run gets slow, look at the
`test-times-<k>` artifacts (JUnit, one per part) first. Dependency caches are saved by develop runs only,
and PRs read them.

Measured 2026-12-29 on the same code, whole workspace (5,471 tests):

| | before | after |
|---|---|---|
| Whole run | 37 min (35 to 55 over that week) | 11 min; 13.5 with no dependency cache |
| Compiling the tests | 4.4 min | 3.4 min; 7 to 8 with no cache |
| Running the tests | 27 min, on one machine | 4 to 5.5 min, on five |
| All tests' own durations added up | 119 min | 50 to 54 min, from the optimised crates |

**Test selection** (`tools/ci/scope.py`, tests in `tools/ci/scope.test.py`) maps the PR's changed
files to workspace crates and tests only those. The crates depending on them wait for the landing run,
and so does everything else a PR can break from outside: `Cargo.lock`, the toolchain, `images/`, `tools/`
and most of `sites/` select no test. That is Joe's decision of 2026-12-29: far more time was going into tests than into
development, and the last 85 finished landing runs had all passed. Clippy still compiles the whole
workspace, tests included, on every PR, so a changed signature is caught there; changed behavior that
only another crate's tests notice turns `develop` red, and is reverted (below).

- **Five crates bring one reader's tests with them** (`ALSO`), because a mistake there means a forged
  request or lost data: `jkbase-seal` → `jkbase-backup`, `jkbase-sigv4` → `jkbase-objectstore-client`,
  `jkbase-backup` → `jkbase-keeper` (which deletes old copies), `jkbase-control` and
  `jkbase-objectstore` → `jkbase-copycheck`. Keep it at a handful.
- **Files outside a crate that its tests read** select that crate (`READ_BY`): `sites/www/`,
  `images/stalwart/settings.json`, `tools/build-runner.sh`. A change to CI itself runs the small
  `jkbase-routing`, so the test jobs are tried before they land.
- An empty diff runs everything, and one that can't be computed fails the check.

**Time limit: a PR run should take under 8 minutes.** `build-test-lint` prints each run's duration and
its ten slowest tests on the run's page, with a warning over 8 minutes (15 for a landing run); it never
fails for it. Over the limit: speed up or drop the slowest tests, don't add machines.

Retargeting a PR (`gh pr edit --base`) does not rerun its checks; close and reopen it so they run
against the new base.

**Docs-only PRs** — every changed path is Markdown, under `docs/` or `.claude/rules/`, or `CLAUDE.md`
— pass all three required jobs without building: `scope` leaves the parts out and the
`build-test-lint` gate runs and passes; `js-sdk` and `tools` skip the rest of their own steps. A `.md` that Rust
code `include_str!`s counts as code, and so does a `.md` inside a crate whose name any of that crate's `.rs` files mention. Never put workflow-level `paths`/`paths-ignore` on a required workflow: a required check that
never starts stays pending and the PR cannot merge.

## Protection (rulesets; admins included)

- **`develop`** (ruleset `protect develop`, no bypass): changes only through a pull request (0 GitHub
  approvals: the required review is the fresh-agent review, which cannot approve under the author's
  own account); `build-test-lint`, `js-sdk`, `tools` must pass, from GitHub Actions; no force-push;
  no deletion.
- **`main`**, two rulesets:
  - `main updates`: nobody may update `main`, except the `promote main` deploy key (its only bypass).
    Its private half exists only as the `PROMOTE_DEPLOY_KEY` secret of the `promote` environment,
    which deploys from `develop` alone, so only `promote.yml` as reviewed onto develop can use it.
  - `protect main` (no bypass, so the deploy key too): the `landing` status from GitHub Actions
    (app 15368) is required; no force-push; no deletion. The status is a backstop only.
- **Why a workflow and not a plain push with a required status**, tested 2026-12-21 on throwaway
  branches: a ruleset's `required_deployments` is not checked on pushes at all, and a required
  status check passes a push when *any* new commit in it carries the status. So `git push origin
  HEAD:main` from a feature branch on top of landed-but-unpromoted develop commits would have landed
  unreviewed code. Worse, any branch's workflow can request `statuses: write` and post `landing` as
  github-actions[bot]. So Promote trusts neither: it checks the exact commit, and the landing run
  itself (event `push`, branch `develop`, `ci.yml`, `landing-gate` succeeded). Only a push to
  protected `develop` can create that run, or a tag named `develop` (a tag push run's head_branch is
  the tag name), which the `tags` ruleset forbids.
- **`landing` status**: posted by `landing-gate` (ci.yml) for the ruleset backstop and for humans.
  A status posted by a person's token is from the wrong app and refused.
- **Tags** (ruleset `tags`, no bypass): no tag may be created except `cli-v*`. Without it a tag
  named `develop` on a commit with a doctored ci.yml would fake a landing run for Promote.
- **`cli-v*` tags** keep their own guard: the `cli-release` environment only deploys from those tags,
  and `release.yml` refuses a tag whose commit is not on `main`.
- **Rotating the deploy key:** add a new write deploy key, `gh secret set PROMOTE_DEPLOY_KEY --env
  promote`, then delete the old key. The ruleset bypass covers every deploy key of the repo, so add
  no other write deploy keys: `gh api repos/joeleaver/jkbase/keys --jq '[.[]|select(.read_only|not)]|length'`
  must print 1 (the prod checkout's `jkbase-server1` key is read-only).

## Red `develop` and urgent fixes

- **Red landing run stops the line.** Revert the breaking merge (`git revert -m 1 <merge>`) in a PR
  that merges on per-PR green, then send the failure to its author for a new PR. No direct push, no
  fixing forward while others merge on top.
- **Urgent prod fix:** a PR to `develop`, then promote once its landing run is green (11 to 14 minutes). There is deliberately no side door into `main`: it takes only
  commits with a green landing run, which only `develop` pushes produce. If `develop` holds work that must not ship yet,
  revert that work on `develop` (by PR) rather than going around it.

## Releasing the CLI

Users install prebuilt binaries (`sites/www/install.sh` / `install.ps1`, served from jkbase.app) and
update with `jkbase upgrade`; both pull GitHub Releases tagged `cli-v<version>`. The CLI and
`jkbase-common` share `[workspace.package] version`, which the server advertises at `GET /cli`.

1. Bump that version in a PR to `develop`; merge on green.
2. Promote that commit (or a later green one) to `main` (see Promotion above).
3. Run the "Release CLI" workflow by hand on `main` (`gh workflow run release.yml --ref main`); it
   builds every target and releases nothing.
4. Tag the promoted commit and push the tag: `git tag cli-v<version> <sha> && git push origin cli-v<version>`.
   `release.yml` checks the tag is on `main` and equals the workspace version, builds linux/macOS/windows, signs
   `SHA256SUMS` in the `cli-release` environment and publishes.
5. Only then deploy the server, or it advertises a release that doesn't exist yet.

Bump `MIN_CLI_VERSION` (`jkbase-common/src/cli_version.rs`) only for a breaking API change. All
installers verify the release signature fail-closed; keys, setup and rotation are in
`docs/cli-release-signing.md`.
