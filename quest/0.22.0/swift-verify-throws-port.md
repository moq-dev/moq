# [XS] Backport the sh/swift/verify.sh throws fix to release

## Goal

`origin/release`'s `sh/swift/verify.sh` carries the throwing `Client()` smoke fix from `main` and `Release Swift Lib` passes cleanly on `release`, without changing Swift SDK APIs.

## Plan

Imported 2026-12-07 from [moq-dev/moq#11040](https://github.com/moq-dev/moq/issues/11040). Placed in `0.22.x` because a port onto `release` is release work rather than a `0-urgent` blocker ([quest/README.md](/quest/README.md)).

Verified `origin/release:sh/swift/verify.sh` has the same broken `let client = Client()` line.

Steps:
- Cherry-pick/backport the `sh/swift/verify.sh` fix from [moq-dev/moq#11351](https://github.com/moq-dev/moq/pull/11351) onto `release` (`let client = try Client()` in the smoke consumer).
- Confirm `Release Swift Lib` passes `Verify staged package resolves` and publishes the Swift wrapper cleanly.
- Open the deletion-only PR on `main` removing this quest once the backport merges.

Public API: none. Wire: none.

## Closes

- [#11040](https://github.com/moq-dev/moq/issues/11040)
