# [XS] Backport #11710 (JS resumed-track finished() and closed waiter fixes) onto release

## Goal

Backport [moq-dev/moq#11710](https://github.com/moq-dev/moq/pull/11710) (`ff78dede0f`, resumed-track `finished()` and `closed` terminal-waiter fixes and regression tests) onto `release` so shipped `@moq/net` settles completion-only waiters without a cursor read.

## Plan

Imported 2026-12-15 (maintainer pick) from [moq-dev/moq#12023](https://github.com/moq-dev/moq/issues/12023). Placed in `0.22.0` as a `release` backport port (per [quest/README.md](/quest/README.md), a failure only `release` carries whose fix is already on `main` is tracked as a port, matching [release-rs-port-10848](/quest/0.22.0/release-rs-port-10848.md)).

Verified state:
- [moq-dev/moq#11710](https://github.com/moq-dev/moq/pull/11710) (`ff78dede0f`, closing `#11252` and `#11253`) already merged to `main`.
- On `release`, the copy closure handler in `js/net/src/resume.ts` returns on error, and `Reader.finished()` can miss a terminal refusal after metadata but before the first group.

Implementation guidance:
- Cherry-pick/backport `ff78dede0f` onto `release` in a PR targeting `release`, preserving buffered group draining and the published `0.22` API.
- Verify callers awaiting only `finished()` or `closed` settle without another cursor read, including when failure precedes delivery of a buffered group.
- Run the backport checks in `RELEASE.md` (including `just gate` and `just api-diff`).
- Once the `release` backport PR merges, remove this quest file in a deletion-only PR into `main` so [#12023](https://github.com/moq-dev/moq/issues/12023) closes cleanly.

Public API: none (preserves `0.22` published API). Wire: none.

## Closes

- [#12023](https://github.com/moq-dev/moq/issues/12023)
