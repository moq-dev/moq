# [XS] Backport the Swift FFI smoke fix and ship the next 0.22.x moq-ffi patch

## Goal

`moq-dev/moq-swift-ffi` publishes a verified `0.22.x` Swift package release from the next `moq-ffi` patch containing the backported smoke fix so SwiftPM consumers can adopt `0.22`.

Non-goals: changing Swift FFI APIs or mutating the `moq-ffi-v0.22.0` tag.

## Plan

Imported 2026-12-06 from [moq-dev/moq#10879](https://github.com/moq-dev/moq/issues/10879). Placed in `m1` per [quest/README.md](/quest/README.md) (ports onto `release` live in `m1`, matching [kt-ffi-secrets-backport](/quest/m1/kt-ffi-secrets-backport.md)).

Decided 2026-12-06 (maintainer, `/quest-import` of [#10879](https://github.com/moq-dev/moq/issues/10879)): ✅ ship the next `0.22.x` `moq-ffi` patch after backporting [moq-dev/moq#10893](https://github.com/moq-dev/moq/pull/10893) to `release` so tag immutability holds and the real tag workflow verifies and publishes the mirror (rejected: manually publishing `0.22.0` to `moq-swift-ffi` from the already-staged XCFramework).

On `moq-ffi-v0.22.0` (run [47711788984](https://github.com/moq-dev/moq/actions/runs/47711788984)), 43 of 44 Release FFI jobs succeeded, and only `Release Swift FFI / Verify staged package resolves` failed because `sh/swift/verify-ffi.sh` still called pre-0.22 `MoqClient()`. As a result, `moq-dev/moq-swift-ffi` still stops at `0.4.29`.

Steps:
- Once [moq-dev/moq#10893](https://github.com/moq-dev/moq/pull/10893) merges to `main`, backport it to `release` and ship the next `0.22.x` `moq-ffi` patch containing that backport.
- Confirm `Release FFI` passes `Release Swift FFI / Verify staged package resolves` on that patch tag and that `moq-dev/moq-swift-ffi` carries the matching `0.22.x` tag.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#10893](https://github.com/moq-dev/moq/pull/10893) merges to `main`. Check with `gh pr view 10893 --repo moq-dev/moq --json state`.

## Closes

- [#10879](https://github.com/moq-dev/moq/issues/10879)

## Related

- [Compile the Swift FFI smoke consumer in Nightly's dry-run](/quest/m3/ci/swift-ffi-dry-run-verify.md) - catches smoke breaks before a tag
