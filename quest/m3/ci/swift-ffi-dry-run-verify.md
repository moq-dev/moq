# [S] Compile the Swift FFI smoke consumer in Nightly's dry-run

## Goal

Nightly's Swift FFI dry-run compiles `sh/swift/verify-ffi.sh`'s smoke consumer against the locally staged `MoqFFI` package on macOS so FFI API breaks fail Nightly rather than a release tag.

Non-goals: testing remote GitHub Release URL and checksum resolution during dry-runs (that stays tag-only).

## Plan

Imported 2026-12-06 from [moq-dev/moq#10894](https://github.com/moq-dev/moq/issues/10894) (culprit: `moq-ffi-v0.22.0` failure in [moq-dev/moq#10879](https://github.com/moq-dev/moq/issues/10879), smoke client fixed in [moq-dev/moq#10893](https://github.com/moq-dev/moq/pull/10893)).

Today `.github/workflows/release-swift-ffi.yml` makes `verify` need the tag-only `release` job (`needs: [ffi, release]`), so Nightly dry-runs never run `sh/swift/verify-ffi.sh`. Note that `sh/swift/package-ffi.sh` writes a remote GitHub Release URL into `Package.swift`, so simply dropping `release` from `needs` would 404 on dry-runs.

Steps:
- Support a dry-run mode in `sh/swift/verify-ffi.sh` (e.g. `--staged-dir` using a local `path:` or a temporary localhost HTTP server via `package-ffi.sh --release-url`) that resolves and builds the smoke consumer against the locally staged XCFramework without hitting GitHub Releases.
- Run that local compile check in `.github/workflows/release-swift-ffi.yml` on non-tag dry-runs on macOS, keeping the remote URL+checksum verification job tag-only.

Public API: none. Wire: none.

## Closes

- [#10894](https://github.com/moq-dev/moq/issues/10894)

## Related

- [Backport the Swift FFI smoke fix and ship the next 0.22.x moq-ffi patch](/quest/0.22.x/swift-ffi-022-patch.md) - the `0.22.0` release failure that exposed this gap
