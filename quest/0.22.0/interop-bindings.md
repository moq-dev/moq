# [L] Kotlin and Swift join the interop matrix

## Goal

`just test interop --all` publishes and subscribes through the Kotlin and Swift
bindings against every other client, so a wrapper regression in
network delivery fails the nightly interop run.

## Plan

At the m0 coverage audit the matrix had five publishers (Rust, Python, Go,
C++, browser JS) and nine subscribers (those five, native Node, native Bun,
C, GStreamer). The binding tests cover less than it looks: Kotlin's and
Swift's smoke tests never deliver a frame over a connection (only a connect
that fails). Updated 2026-12-10: dropped Dart from this quest because Dart
bindings are deleted in [moq-dev/moq#11332](https://github.com/moq-dev/moq/pull/11332).

Every binding wraps moq-ffi, so this tests each wrapper's marshalling of
timestamps, catalogs, and close, not the Rust core the Python, Go, and C++
clients already cover.

- Add `test/interop/clients/{kt,swift}` speaking the same CLI contract
  as the Python and Go clients, built from this checkout, and register them
  in `test/interop/interop.sh` for both roles.
- Kotlin on the JVM runs on the existing Linux interop runner.
- Open: Swift. On Linux it needs a Swift toolchain in the interop job; the
  alternative is a macOS nightly job that runs only the Swift pairs.
  Recommendation: Linux, so one matrix covers every pair, unless the
  toolchain pushes the job past its time budget.
- Interop runs nightly (`interop.yml`'s schedule), not through a PR path
  filter (decided 2026-10-20, maintainer, because main PRs skip cloud CI
  since #6038 and interop does not gate merges). The new clients join that
  nightly matrix; add `kt/` and `swift/` to the release-PR path
  filter only if the release line backports them.

Public API: none. Wire: none.

## Related

- [Mobile completion](/quest/m3/mobile-completion.md) - the Swift and Kotlin bindings over Rust-owned capture
