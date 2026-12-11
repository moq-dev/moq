# [XS] Stamp 0.22.0 headings over unheaded CHANGELOG entries

## Goal

Every published Rust crate whose `0.22.0` (or `0.0.27` for `moq-e2ee`) entries still sit directly under `## [Unreleased]` in `CHANGELOG.md` has its released `release-plz` heading stamped above those entries on `main` (the `release` branch backfill already landed in [moq-dev/moq#11134](https://github.com/moq-dev/moq/pull/11134), so no `release-plz` PR hold is needed).

## Plan

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#11017](https://github.com/moq-dev/moq/issues/11017)):
- ✅ Block the next `release-plz` release in `0-urgent` for the `0.22.0` changelog backfill, and track the `release` backport landing and `sh/version.py` root-cause fix in [version-changelog-headings](/quest/0.22.0/version-changelog-headings.md) (rejected: leaving everything in `0.22.x` without blocking `#11024`; closing and relying on `MIGRATE.md` alone).

Implementation guidance:
- Audit every published Rust crate's `CHANGELOG.md` on `main` (including `hang`, `moq-net`, `moq-auth`, `moq-relay`, `moq-tokio`, `moq-e2ee`, `moq-audio`, `moq-hls`, and any other crate with `0.22.0` entries still under `## [Unreleased]`).
- Insert the matching `release-plz` compare-link heading (`## [<version>](https://github.com/moq-dev/moq/compare/<crate>-v<prev>...<crate>-v<version>) - <YYYY-MM-DD>`, or `## [<version>] - <YYYY-MM-DD>` if the crate has no prior tag, matching existing `CHANGELOG.md` entries such as `rs/moq-audio/CHANGELOG.md:207-225`) between `## [Unreleased]` and the `0.22.0` entries, keeping any post-`0.22.0` unreleased bullets under `## [Unreleased]`.
- Keep changes limited to `CHANGELOG.md` files so the commit cherry-picks cleanly onto `release`.
- Note: the `release` branch backfill already landed in [moq-dev/moq#11134](https://github.com/moq-dev/moq/pull/11134) (`071ae9e3c4`, merged 2026-12-08 ahead of `#11024`), so only `main`'s `CHANGELOG.md` headings remain here and no `release-plz` hold or backport PR is needed. Permanent `sh/version.py` automation stays in [version-changelog-headings](/quest/0.22.0/version-changelog-headings.md).

Public API: none. Wire: none.

## Related

- [Stamp changelog headings in sh/version.py and port 0.22.0 headings to release](/quest/0.22.0/version-changelog-headings.md) - permanent `sh/version.py` fix, `release` port, and `## Closes` owner for `#11017`
- [moq-dev/moq#11017](https://github.com/moq-dev/moq/issues/11017) - original report
