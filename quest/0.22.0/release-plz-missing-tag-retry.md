# [S] Verify and retry missing release-plz git tags

## Goal

A `release-rs.yml` publish run on `release` verifies that every published
workspace crate version has its `<crate>-v<version>` git tag on `origin` and
creates any missing tag with retries, even when `release-plz release` exits
non-zero partway through after publishing crates.

## Plan

Verified root cause (correcting the premise in
[#13710](https://github.com/moq-dev/moq/issues/13710)): release PR
[#13658](https://github.com/moq-dev/moq/pull/13658) was not rebased (it had no
force-push event and two commits total). The SHAs reported in the failure logs
(`11af01a7`, `e533ad06`) were annotated tag objects pointing at `448b3925` where
GitHub transiently returned 422/403 on ref creation. On rerun, `release-plz`
skipped crates already published on crates.io, so the missing tags were never
retried and downstream tag-triggered workflows (`moq-ffi-v*`, `libmoq-v*`,
`moq-relay-v*`, `moq-cli-v*`, `moq-gst-v*`, etc.) did not run until the tags
were recreated by hand. Do not chase release-PR rebasing or change how
`release-plz` updates its release PR branch.

A separate urgent PR on `release` reverts
[#13700](https://github.com/moq-dev/moq/pull/13700) (`git_tag_enable = false`).
`.release-plz.toml` on `main` already keeps git tags enabled
(`git_release_enable = false` with `git_tag_enable` at its default `true`); this
quest plans the permanent fix on `main`.

Decided 2026-12-24 (maintainer): ✅ add a post-`release-plz release` step in
`rs/justfile` (`release` recipe, lines 734-736) and
`.github/workflows/release-rs.yml` (`Release` step, lines 94-97) that verifies
tags for published workspace crate versions and creates any missing tag with
retries, running even if `release-plz release` exits non-zero after publishing
crates (rejected: changing `release-plz` PR rebase/update behavior, since PR
#13658 was never rebased; leaving `git_tag_enable = false` permanently).

Implementation steps:

1. Update the `release` recipe in `rs/justfile` (lines 734-736) and its
   invocation in `.github/workflows/release-rs.yml` (lines 94-97) so that
   `release-plz release --git-token "$GITHUB_TOKEN"` captures its exit status
   and always runs tag verification/reconciliation before returning. If
   `release-plz release` failed (for example on a transient GitHub tag error or
   30-minute OIDC token expiry), still reconcile tags for every crate that
   published, then propagate the non-zero exit status without running
   `release-plz release-pr`.
2. Add a small reconciliation script (for example under `sh/rs/` or `sh/gh/`,
   with unit tests registered in `sh/gh/test.txt` and `quest.toml` per
   `CONTRIBUTING.md`):
   - Read publishable workspace crates and their versions from
     `cargo metadata --no-deps --format-version 1` (skipping crates with
     `publish = []`).
   - Query existing tags on `origin` (for example `git ls-remote --tags origin`)
     to find any `<crate>-v<version>` tag that is missing.
   - For each missing tag, confirm via the crates.io sparse index or API that
     that exact crate version is published on crates.io, then read `git.sha1`
     from `.cargo_vcs_info.json` inside the published `.crate` tarball and
     verify that commit exists in the local checkout (`release-rs.yml` checks
     out with `fetch-depth: 0`). Never tag an unpublished crate version, and
     never blindly tag `HEAD` without verifying the published commit, so
     tag-triggered binary/FFI/Docker/Nix workflows cannot ship artifacts built
     from a different commit under a published version tag; fail loud if
     `.cargo_vcs_info.json` is missing or its `git.sha1` is not found locally.
   - Create and push each missing annotated `<crate>-v<version>` tag pointing at
     that verified `git.sha1` commit using the workflow's GitHub App token
     (`GITHUB_TOKEN` from `steps.generate-token.outputs.token`, matching
     `.github/workflows/release-rs.yml` lines 60-76 so pushed tags trigger
     downstream Actions workflows), with bounded exponential backoff retries on
     transient GitHub 422/403/5xx errors.
   - Fail loud (non-zero exit) if any published crate still lacks its tag after
     retries are exhausted.
3. Add unit tests for the reconciliation script with mocked git and crates.io
   responses covering: all tags already present (no-op), missing tag for a
   published crate created at its `.cargo_vcs_info.json` `git.sha1` commit
   (including when `HEAD` has moved past that commit), missing or unknown
   `git.sha1` failing loud instead of tagging `HEAD`, transient push/API failure
   retried to success, exhausted retries failing loud, unpublished crate
   skipped, and a non-zero `release-plz release` exit still reconciling
   published crates before returning non-zero.
4. Backport to `release` if appropriate per [Releases](/RELEASE.md#releases):
   once this lands on `main`, port it onto `release` in a separate PR (unless an
   on-demand cut is about to carry it immediately) so `release` publishes get
   missing-tag recovery right away.

Public API: none. Wire: none.

## Closes

- [#13710](https://github.com/moq-dev/moq/issues/13710)

## Related

- [Replace release-plz with rust2-release](/quest/0.24/release-rust2.md) - supersedes `release-plz` once `rust2-release` lands
- [Cut an on-demand patch release](/quest/0.22.0/release/cut.md) - carries this fix onto `release` if not backported separately first
