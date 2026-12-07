# [XS] Stamp 0.22.0 headings over unheaded CHANGELOG entries

## Goal

Every published Rust crate whose `0.22.0` (or `0.0.27` for `moq-e2ee`) entries still sit directly under `## [Unreleased]` in `CHANGELOG.md` has its released `## [<version>] - <date>` heading stamped above those entries on `main` (and ready to port onto `release`) before [moq-dev/moq#11024](https://github.com/moq-dev/moq/pull/11024) merges, so `release-plz` never publishes `0.22.0` `[**breaking**]` bullets under a `0.22.1` patch heading.

## Plan

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#11017](https://github.com/moq-dev/moq/issues/11017)):
- ✅ Block the next `release-plz` release in `0-urgent` for the `0.22.0` changelog backfill, and track the `sh/version.py` root-cause fix and `release` port in [version-changelog-headings](/quest/0.22.x/version-changelog-headings.md) (rejected: leaving everything in `0.22.x` without blocking `#11024`; closing and relying on `MIGRATE.md` alone).

Implementation guidance:
- Audit every published Rust crate's `CHANGELOG.md` on `main` (including `hang`, `moq-net`, `moq-auth`, `moq-relay`, `moq-tokio`, `moq-e2ee`, `moq-audio`, `moq-hls`, and any other crate with `0.22.0` entries still under `## [Unreleased]`).
- Insert the matching `## [0.22.0] - 2026-12-06` (or the crate's exact `0.22.0` cut version and date, e.g. `moq-e2ee` `0.0.27`) heading between `## [Unreleased]` and the `0.22.0` entries, keeping any post-`0.22.0` unreleased bullets under `## [Unreleased]`.
- Keep changes limited to `CHANGELOG.md` files so the fix can be backported cleanly onto `release` before [moq-dev/moq#11024](https://github.com/moq-dev/moq/pull/11024) merges (per `quest/0-urgent/README.md`, porting to `release` is tracked in `0.22.x` so this `0-urgent` quest clears once `main` lands).

Public API: none. Wire: none.

## Related

- [Stamp changelog headings in sh/version.py and port 0.22.0 headings to release](/quest/0.22.x/version-changelog-headings.md) - permanent `sh/version.py` fix, `release` port, and `## Closes` owner for `#11017`
- [moq-dev/moq#11017](https://github.com/moq-dev/moq/issues/11017) - original report
