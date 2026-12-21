# Branches, CI tiers, promotion and releases

How work lands in jkbase. Read before changing CI (`.github/workflows/`), branch protection or the
release steps. `.github/workflows/ci.yml` is the source of truth for what each tier runs; this doc
says why and how the pieces fit.

## Branches

- **`develop` is the default branch.** Every PR targets it, and every new branch or worktree starts
  from `origin/develop`. A PR merges once it has a fresh-agent review and its per-PR checks are green.
- **`main` is what prod runs.** `tools/deploy-server.sh` does `git pull --ff-only` in the prod
  checkout, which tracks `main`. Nothing but promotion moves `main`.
- **Promotion** fast-forwards `main` to a `develop` commit whose landing run passed:

  ```bash
  git fetch origin
  git push origin <sha>:main      # <sha>: a develop commit with a green landing-gate
  ```

  Find the newest promotable commit with
  `gh run list --workflow CI --branch develop --event push --status success --limit 1 --json headSha`.
  The push is refused unless `<sha>` has a successful deployment to the `landing` environment (the
  `main` ruleset's deployment rule) and is a fast-forward of `main` (its no-force-push rule). Promote whenever `develop` is green with something worth shipping, at least
  daily while work lands, and before every release or prod deploy. The jkbase master session owns
  watching `develop` and promoting. If merges arrive faster than a landing run, each run is cancelled
  by the next and nothing becomes promotable: hold merges briefly to let one run finish.

## Tiers

| Tier | When | What runs | Required where |
|---|---|---|---|
| **Per PR** | every `pull_request` | `build-test-lint`: workspace clippy (`-D warnings`), `cargo check -p jkbase-server` without test-support, the I-2/I-3 invariant gates, and `cargo test` for the crates the PR changes **plus every workspace crate depending on them** (feature-gated substrate backends only when `jkbase-substrate` is selected). `js-sdk`: SigV4 cross-validation. `tools`: rhypedb cover guard, scope-selection tests, bridge egress netns test. | `develop`: `build-test-lint`, `js-sdk`, `tools` |
| **Per landing** | every push to `develop` | All of the above with `cargo test --workspace` and every substrate backend, then `landing-gate` (needs all three green) records a deployment to the `landing` environment. Superseded runs are cancelled (`concurrency`), so one run covers a burst of merges. | `main`: a successful `landing` deployment on the pushed commit |
| **Per release** | by hand, before a CLI release | `Release CLI` (`.github/workflows/release.yml`) on `main` via `workflow_dispatch`: all five targets including macOS, plus the installer tests. PRs touching the CLI run its Linux/Windows subset (path-filtered, so it is never a required check). | before tagging `cli-v*` |

**Test selection** (`tools/ci/scope.py`, tests in `tools/ci/scope.test.py`) maps the PR's changed
files to workspace crates and adds their reverse dependencies. It fails closed: any changed path no
crate owns (`Cargo.lock`, `rust-toolchain.toml`, workflows, `tools/`, `images/`, `sites/` …) runs the
whole workspace, and so does an empty or uncomputable diff. Only `sdk/js/` is known not to touch Rust.
What per-PR selection can miss the landing run catches: feature unification across crates, or a test
reading another crate's file (jkbase-server's on-box tests read jkbase-agent's
`tests/fixtures/echo-component.wasm`, so a change there alone does not select jkbase-server).
Retargeting a PR (`gh pr edit --base`) does not rerun its checks; close and reopen it so they run
against the new base.

**Docs-only PRs** — every changed path is Markdown, under `docs/` or `.claude/rules/`, or `CLAUDE.md`
— pass all three required jobs without building: each job's first step detects the diff and skips the
rest of its own steps, so the check runs and succeeds. A `.md` that Rust code `include_str!`s counts as
code, and so does a `.md` inside a crate whose name any of that crate's `.rs` files mention. Never put workflow-level `paths`/`paths-ignore` on a required workflow: a required check that
never starts stays pending and the PR cannot merge.

## Protection (rulesets, no bypass actors, so admins too)

- **`develop`** (`protect develop`): changes only through a pull request (0 GitHub approvals: the
  required review is the fresh-agent review, which cannot approve under the author's own account);
  `build-test-lint`, `js-sdk`, `tools` must pass, from GitHub Actions; no force-push; no deletion.
- **`main`** (`protect main`): every pushed commit needs a successful deployment to `landing`; no
  force-push; no deletion. No pull-request rule, because promotion is a push. The `landing`
  environment's branch policy allows only `develop`, so only a `develop` push run can produce that
  deployment through a workflow, and `develop` only holds reviewed PRs. The gate assumes nobody with
  write access creates `landing` deployments by hand through the REST API: never do that, and never
  give a workflow `deployments: write`. (Fork PRs only ever get a read-only token.)
- **`cli-v*` tags** keep their own guard: the `cli-release` environment only deploys from those tags.

## Red `develop` and urgent fixes

- **Red landing run stops the line.** Revert the breaking merge (`git revert -m 1 <merge>`) in a PR
  that merges on per-PR green, then send the failure to its author for a new PR. No direct push, no
  fixing forward while others merge on top.
- **Urgent prod fix:** a PR to `develop`, then promote once its landing run is green (10–12 minutes
  as measured in December 2026). There is deliberately no side door into `main`: it takes only commits with a `landing`
  deployment, which only `develop` push runs produce. If `develop` holds work that must not ship yet,
  revert that work on `develop` (by PR) rather than going around it.

## Releasing the CLI

Users install prebuilt binaries (`sites/www/install.sh` / `install.ps1`, served from jkbase.app) and
update with `jkbase upgrade`; both pull GitHub Releases tagged `cli-v<version>`. The CLI and
`jkbase-common` share `[workspace.package] version`, which the server advertises at `GET /cli`.

1. Bump that version in a PR to `develop`; merge on green.
2. Promote that commit (or a later green one) to `main`.
3. Run the "Release CLI" workflow by hand on `main` (`gh workflow run release.yml --ref main`); it
   builds every target and releases nothing.
4. Tag the promoted commit and push the tag: `git tag cli-v<version> <sha> && git push origin cli-v<version>`.
   `release.yml` checks the tag is on `main` and equals the workspace version, builds linux/macOS/windows, signs
   `SHA256SUMS` in the `cli-release` environment and publishes.
5. Only then deploy the server, or it advertises a release that doesn't exist yet.

Bump `MIN_CLI_VERSION` (`jkbase-common/src/cli_version.rs`) only for a breaking API change. All
installers verify the release signature fail-closed; keys, setup and rotation are in
`docs/cli-release-signing.md`.
