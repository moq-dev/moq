# [XS] Stamp 0.22.0 headings over unheaded CHANGELOG entries

## Goal

Every published Rust crate whose `0.22.0` (or `0.0.27` for `moq-e2ee`) entries still sit directly under `## [Unreleased]` in `CHANGELOG.md` has its released `release-plz` heading stamped above those entries on `main`, and the `release` backport PR is opened with [moq-dev/moq#11201](https://github.com/moq-dev/moq/pull/11201) held (drafted or explicitly held; earlier `#11024` already merged on 2026-12-08) until that backport merges, so `release-plz` never publishes `0.22.0` `[**breaking**]` bullets under a `0.22.1` patch heading.

## Plan

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#11017](https://github.com/moq-dev/moq/issues/11017)):
- ✅ Block the next `release-plz` release in `0-urgent` for the `0.22.0` changelog backfill, and track the `release` backport landing and `sh/version.py` root-cause fix in [version-changelog-headings](/quest/0.22.0/version-changelog-headings.md) (rejected: leaving everything in `0.22.x` without blocking `#11024`; closing and relying on `MIGRATE.md` alone).

Implementation guidance:
- Audit every published Rust crate's `CHANGELOG.md` on `main` (including `hang`, `moq-net`, `moq-auth`, `moq-relay`, `moq-tokio`, `moq-e2ee`, `moq-audio`, `moq-hls`, and any other crate with `0.22.0` entries still under `## [Unreleased]`).
- Insert the matching `release-plz` compare-link heading (`## [<version>](https://github.com/moq-dev/moq/compare/<crate>-v<prev>...<crate>-v<version>) - <YYYY-MM-DD>`, or `## [<version>] - <YYYY-MM-DD>` if the crate has no prior tag, matching existing `CHANGELOG.md` entries such as `rs/moq-audio/CHANGELOG.md:207-225`) between `## [Unreleased]` and the `0.22.0` entries, keeping any post-`0.22.0` unreleased bullets under `## [Unreleased]`.
- Keep changes limited to `CHANGELOG.md` files so the commit cherry-picks cleanly onto `release`.
- **Prevent `#11201` from racing the `release` backport**: earlier `release-plz` PR [moq-dev/moq#11024](https://github.com/moq-dev/moq/pull/11024) already merged on 2026-12-08; check what landed on `release`, keep changes limited to `CHANGELOG.md`, and per `quest/0/README.md`, clear this `0` quest once `main` lands so it does not deadlock the `release` backport PR itself. Before marking this PR ready/deleting this quest, convert [moq-dev/moq#11201](https://github.com/moq-dev/moq/pull/11201) (or any active `release-plz` PR) to draft and open the `release` backport PR so it cannot merge ahead of the `release` backfill (tracked to completion in [version-changelog-headings](/quest/0.22.0/version-changelog-headings.md)).

Public API: none. Wire: none.

## Related

- [Stamp changelog headings in sh/version.py and port 0.22.0 headings to release](/quest/0.22.0/version-changelog-headings.md) - permanent `sh/version.py` fix, `release` port, and `## Closes` owner for `#11017`
- [moq-dev/moq#11017](https://github.com/moq-dev/moq/issues/11017) - original report
