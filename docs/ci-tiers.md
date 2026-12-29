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
  **Merge in bundles, and let a landing run get past its builds before the next one** (`lint` done, `tests`
  past `Build the tests`): each then saves what the same job of every PR starts from. Until then each open PR builds again whatever was merged
  since the last saved one (measured: 206 s for a PR that takes 127 s with an up-to-date one).

## Tiers

| Tier | When | What runs | Required where |
|---|---|---|---|
| **Per PR** | every `pull_request` | `build-test-lint`: workspace clippy (`-D warnings`), `cargo check -p jkbase-server` without test-support, the I-2/I-3 invariant gates, and the fast tests of the crates the PR changes, **not of the crates depending on them** (feature-gated substrate backends only when `jkbase-substrate` is selected), with those of their tests that are not quick yet in a job beside them (`slow-tests`). `js-sdk`: SigV4 cross-validation. `tools`: rhypedb cover guard, scope-selection tests, bridge egress netns test, the backup watcher under real systemd (`backup-watch-systemd-255`, not required: the same on Ubuntu 24.04); the netns, systemd and udev steps only if a path outside the crates changed. **A draft** gets only `lint`, reported as `draft-lint`: `build-test-lint` is missing until the PR is marked ready and has run in full, so no draft's green can let it be merged. | `develop`: `build-test-lint`, `js-sdk`, `tools` |
| **Per landing** | every push to `develop` | All of the above for the whole workspace, every substrate backend included, and every crate's slow tests; then `landing-gate` (needs all five green, `build-test-lint` standing for its parts) posts the `landing` status. Superseded runs are cancelled (`concurrency`), so one run covers a burst of merges. | `main`: Promote requires the run's `landing-gate` success; the ruleset requires the `landing` status |
| **Per release** | by hand, before a CLI release | `Release CLI` (`.github/workflows/release.yml`) on `main` via `workflow_dispatch`: all five targets including macOS, plus the installer tests. PRs changing the CLI crate or its installer run its Linux/Windows subset (path-filtered, so it is never a required check). | before tagging `cli-v*` |
| **Per prod release** | by hand, before a deploy | one short run on the KVM test host, about 10 minutes: `tools/dev test` builds a real app in a microVM and fetches a page from it. | not in CI |
| **Once per design** | by hand, when a design is made or really changes | simulations, load, long series of failures. Kept out of the suite; the result goes in the PR. | nowhere |

**What belongs in the suite** (Joe, 2026-12-29): quick unit tests of rules with many cases (limits,
permissions, billing, parsing, what may be deleted) and integration tests through an interface: the
HTTP API, the CLI, a crate's public functions. Prefer the second kind; a private step that such a test
already shows needs none of its own. A fixed mistake gets a test only if it could come back unnoticed
and would really hurt.

**A design is validated once.** Whether 70 days of backups pile anything up, or a restore survives a
crash at any step, is asked when the design is made, not on every merge. The suite had such tests until
2026-12-29: the keeper's simulator (`crates/jkbase-keeper/src/sim*`), the mail queue's load tests
(`crates/jkbase-mail-admin`, `tests::queue_long`) and the crash series of restores and sends
(`jkbase-server`, `offsite`). They are in commit `ce889081`. Changing how the keeper decides, or how a
restore or a send resumes? Take them from there, run them once, and put the result in the PR.

**How `build-test-lint` is built** (since 2026-12-29). The check itself is a gate over parallel jobs;
none of them is required by name, so they may be split or renamed without touching a ruleset:

- `scope` runs the test selection below.
- `lint`: clippy, the check without test-support, the I-2/I-3 gates.
- `tests`: builds the test programs of the crates `scope` names, and every library's own tests, because cargo
  has no flag for one library's (`tools/ci/targets.py`; after a merge the whole workspace's); runs the fast
  tests of the named crates with `cargo nextest`
  (pinned with its checksum in `.github/actions/nextest`), names the slow ones, and runs every
  crate's doctests. Always `--workspace`, with cargo's target flags to leave programs out: `-p` would
  give the dependencies other features, so none of the kept build would fit. A PR to a crate the server is built
  on so doesn't compile the server's test program; that it still compiles shows in `lint`.
- `slow-tests`, when a selected crate has any: those not quick yet. It builds its own test programs, so that
  neither job waits for the other.
- `substrate`, when selected: the feature-gated backends, and the trybuild test, which needs cargo.
- `build-test-lint` runs `tools/ci/gate.py` with `if: always()`: green only if each job above
  succeeded, or was skipped because `scope` said so. A new part goes in its `needs` **and** in
  gate.py's `JOBS`; the gate refuses a list that differs.

**The kept build.** `lint` and `tests` each start from the `target` directory of the last landing run
(`.github/actions/rust`; `slow-tests` takes that of `tests`), workspace crates included, so only the changed crates and their dependents
compile; on a PR, `tests` leaves out the dependents that are programs without a library, such as the server. Cargo goes by file times and a checkout makes every file new, so `tools/ci/mtimes.py` gives
the files whose content is the same an old time. Only landing runs save it, without the programs
of integration tests and examples (`tools/ci/prune.py`): 2 GB that a PR would fetch and never use. It also drops the older of the two states the compiler keeps of each crate, which nothing reads. After a change to
`Cargo.lock`, a `Cargo.toml`, the toolchain or `ci.yml`, the next landing run builds from nothing: a build
made with a feature since switched off would otherwise pass for new when it is switched on again.

**A quick test stays under a second.** Every run names those that took longer on its page
(`tools/ci/slow.py`). A PR fails only for one that takes over three seconds, also when measured again
alone; a landing run never fails for it, because a slow machine must not hold up a promotion. Make such a
test quick: a paused clock for a real wait, a smaller amount, a store in memory.

`tools/ci/slow-tests.txt` lists the tests that took over a second when it was made and are not quick
yet, each with its crate. They run in a job of their own (`slow-tests`) beside the quick ones: on PRs that change
that crate, and all of them in every landing run. Only a failure counts there, never the time: some guard
restores and logins against a change in a crate underneath. The list should only get shorter: whoever touches a test
that has become quick takes it off. A test that is renamed or moved to another crate takes its line
along, or it runs as a quick one.

Rules for tests that follow from this: each test is a process of its own, up to four at a time on one
machine, so a lock in a `static` keeps no two tests apart, and names in the temp directory need the
process id. There are no retries: a test that fails now and then gets its cause fixed. The slowest tests
spent their time in dependencies built without optimisation; the root `Cargo.toml` builds those at
`opt-level = 3` in dev and test builds.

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
  `jkbase-routing`, so the `tests` job is tried before it lands (`substrate` is not).
- An empty diff runs everything, and one that can't be computed fails the check.

**A PR run should take 2 to 3 minutes** (Joe, 2026-12-29). `build-test-lint` prints each run's duration
and its ten slowest tests on the run's page, with a warning over 3 minutes (10 for a landing run); it never fails for it. The `test-times` artifact has every test's time and cargo's build timings.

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
- **Urgent prod fix:** a PR to `develop`, then promote once its landing run is green. There is deliberately no side door into `main`: it takes only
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
