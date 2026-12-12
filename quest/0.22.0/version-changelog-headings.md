# [S] Stamp changelog headings in sh/version.py and port 0.22.0 headings

## Goal

`sh/version.py` automatically stamps the `release-plz` heading below `## [Unreleased]` during `just version` whenever a crate's `[Unreleased]` section is non-empty (with `RELEASE.md` updated to document it), so future minor cuts never leave released entries under `[Unreleased]` (the `release` branch `0.22.0` backfill already landed in [moq-dev/moq#11134](https://github.com/moq-dev/moq/pull/11134)).

## Plan

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#11017](https://github.com/moq-dev/moq/issues/11017)):
- ✅ Automate the root cause in `sh/version.py` by inserting the released version heading below `## [Unreleased]` during `just version` whenever `[Unreleased]` has entries (rejected: keeping `sh/version.py` changelog-free with a manual check in `just release-check` / `RELEASE.md`).

Implementation guidance:
- Update `sh/version.py` (around lines 262-292, which currently keeps disposable temp changelogs for `release-plz set-version` so published headings are never renamed) so that after `set-version` updates crate manifests, `sh/version.py` itself stamps a `release-plz`-formatted compare-link heading (`## [<target>](https://github.com/moq-dev/moq/compare/<crate>-v<prev>...<crate>-v<target>) - <YYYY-MM-DD>`, falling back to `## [<target>] - <YYYY-MM-DD>` when no prior heading/tag exists, matching `rs/moq-audio/CHANGELOG.md:207-225`) below `## [Unreleased]` whenever `[Unreleased]` contains entries. Leave empty `[Unreleased]` sections and existing published headings untouched, and keep the step idempotent if the target heading already exists.
- Update `RELEASE.md:55` (and comments in `sh/version.py:262-263`) to reflect that `set-version` still uses disposable changelogs to protect published history while `just version` stamps the new heading over non-empty `[Unreleased]` entries.
- Add unit tests covering non-empty `[Unreleased]` (with and without a prior version heading for compare links), empty `[Unreleased]`, and already-headed changelogs in `sh/version.test.py`.

Public API: none. Wire: none.

## Closes

- [#11017](https://github.com/moq-dev/moq/issues/11017)
