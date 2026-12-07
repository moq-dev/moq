# [XS] Backport the Swift FFI smoke fix and ship moq-ffi 0.22.1

## Goal

`moq-dev/moq-swift-ffi` publishes a verified `0.22.1` Swift package release so SwiftPM consumers can adopt `0.22`.

Non-goals: changing Swift FFI APIs or mutating the `moq-ffi-v0.22.0` tag.

## Plan

Imported 2026-12-06 from [moq-dev/moq#10879](https://github.com/moq-dev/moq/issues/10879).

Decided 2026-12-06 (maintainer, `/quest-import` of [#10879](https://github.com/moq-dev/moq/issues/10879)): ✅ ship `moq-ffi` `0.22.1` after backporting [moq-dev/moq#10893](https://github.com/moq-dev/moq/pull/10893) to `release` so tag immutability holds and the real tag workflow verifies and publishes the mirror (rejected: manually publishing `0.22.0` to `moq-swift-ffi` from the already-staged XCFramework).

On `moq-ffi-v0.22.0` (run [47711788984](https://github.com/moq-dev/moq/actions/runs/47711788984)), 43 of 44 Release FFI jobs succeeded, and only `Release Swift FFI / Verify staged package resolves` failed because `sh/swift/verify-ffi.sh` still called pre-0.22 `MoqClient()`. As a result, `moq-dev/moq-swift-ffi` still stops at `0.4.29`.

Steps:
- Once [moq-dev/moq#10893](https://github.com/moq-dev/moq/pull/10893) merges to `main`, backport it to `release` and cut `moq-ffi` `0.22.1` (or verify it rides the next `0.22.1` FFI patch release).
- Confirm `Release FFI` passes `Release Swift FFI / Verify staged package resolves` and `moq-dev/moq-swift-ffi` has the `0.22.1` tag.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#10893](https://github.com/moq-dev/moq/pull/10893) merges to `main`. Check with `gh pr view 10893 --repo moq-dev/moq --json state`.

## Closes

- [#10879](https://github.com/moq-dev/moq/issues/10879)

## Related

- [Compile the Swift FFI smoke consumer in Nightly's dry-run](/quest/m3/ci/swift-ffi-dry-run-verify.md) - catches smoke breaks before a tag
