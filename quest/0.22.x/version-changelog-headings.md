# [S] Stamp changelog headings in sh/version.py and port 0.22.0 headings

## Goal

`sh/version.py` automatically stamps `## [<target>] - <date>` below `## [Unreleased]` during `just version` whenever a crate's `[Unreleased]` section is non-empty, and the `0.22.0` changelog headings from [changelog-022-headings](/quest/0-urgent/changelog-022-headings.md) are ported onto `release` so future minor cuts never leave released entries under `[Unreleased]`.

## Plan

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#11017](https://github.com/moq-dev/moq/issues/11017)):
- ✅ Automate the root cause in `sh/version.py` by inserting `## [<target>] - <date>` below `## [Unreleased]` during `just version` whenever `[Unreleased]` has entries (rejected: keeping `sh/version.py` changelog-free with a manual check in `just release-check` / `RELEASE.md`).

Implementation guidance:
- Port the `0.22.0` `CHANGELOG.md` heading backfill from [changelog-022-headings](/quest/0-urgent/changelog-022-headings.md) onto `release` (if not already ported) and verify `release-plz` PR [moq-dev/moq#11024](https://github.com/moq-dev/moq/pull/11024) no longer files `0.22.0` breaking bullets under `0.22.1`.
- Update `sh/version.py` (around lines 262-292, where disposable temp changelogs are currently passed to `release-plz set-version`) so bumping a crate's version inserts `## [<target>] - <YYYY-MM-DD>` below `## [Unreleased]` whenever `[Unreleased]` contains entries, leaving empty `[Unreleased]` sections untouched and staying idempotent if the heading already exists.
- Add unit tests covering non-empty `[Unreleased]`, empty `[Unreleased]`, and already-headed changelogs in `sh/version.py`'s test suite.

Public API: none. Wire: none.

## Required

- [Stamp 0.22.0 headings over unheaded CHANGELOG entries](/quest/0-urgent/changelog-022-headings.md) - lands the `0.22.0` backfill on `main`

## Closes

- [#11017](https://github.com/moq-dev/moq/issues/11017)
