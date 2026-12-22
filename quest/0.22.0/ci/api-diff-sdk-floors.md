# [XS] Hold the Go, Swift, and Kotlin floors in api-diff

## Goal

`just api-diff --deny` fails when a published Go, Swift, or Kotlin package
raises its minimum toolchain or platform. Unchanged and lowered floors pass, and
one the check can't read is an error.

## Plan

Decided 2026-12-21 (maintainer, `/quest-import`): ✅ extend the existing check
to these SDKs.

Extends `sh/api-diff/floors.py`. Add to `floors()` and `MANIFEST`:

- **Go**: the `go` directive in `go/ffi/go.mod`, `go/wrapper/go.mod`, and the
  four published `go/ffi/lib/*/go.mod`, keyed by module path.
- **Swift**: `swift-tools-version` and each entry of `platforms` in
  `swift/Package.swift.template` and `swift/ffi/Package.swift.template`. Read
  both spellings in use, `.iOS(.v16)` and `.macOS("12.3")`.
- **Kotlin**: `minSdk`, `jvmTarget`, and the Java `sourceCompatibility` and
  `targetCompatibility` in `kt/moq/build.gradle.kts` and
  `kt/moq-ffi/build.gradle.kts`. Those all sit in the Android blocks: `jvm()`
  sets no `jvmTarget`, so the published JVM jar's floor follows the release
  workflow's JDK. Pin it to 17, today's value, in both modules and read it too.
  The baseline lacks the pin until the next release, and `compare()` calls a
  first declaration a break, so read its absence there, and only there, as 17.

`compare()` reads a missing floor as dropped, which passes. A declaration these
parsers fail to find must therefore raise an error rather than return nothing. A
platform removed from a `platforms` list that still parses counts as dropped.

Add the new manifests to `[tests.tooling-floors]` in `quest.toml`, or a change
to one won't run the test. Extend `floors.test.py` with raised, unchanged,
lowered, and unreadable cases per language, and update the floors description in
`doc/setup/dev.md` and `RELEASE.md`.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: https://github.com/moq-dev/moq/pull/12841 to merge, which adds `sh/api-diff/floors.py`

## Closes

- [#12875](https://github.com/moq-dev/moq/issues/12875)
