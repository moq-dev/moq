# [S] The Rust test selector runs moq-net's async tests and kio-macros' tests

## Goal

A diff confined to `rs/moq-net/tests/`, `benches/`, or `examples/` runs moq-net's
`async`-gated tests in `just check` and the merge queue's `just ci`, and a diff under
`rs/kio/macros/` selects and tests `kio-macros`, so neither kind of change can land with its
tests compiled away. `sh/rs/select.test.py` covers both.

## Plan

Decided 2026-11-29 (maintainer, /quest-run): ✅ keep the re-review findings this quest tracks (rejected: drop them).

Found by the retroactive review of PRs merged under quest v0.27.0 to v0.29.0. It sits in m3, not m0: Nightly's `just gate` runs the full suite, so a skipped test still surfaces within a day. The fixing PR
lists each culprit under `## Caused by` and adds a `select.test.py` case per bug.

- **Test-only moq-net diffs build without `async`.** Since the test phase takes
  `required-features` from tested targets only (`sh/rs/select.sh:351-353`), the benches'
  `moq-net/fuzz` (which turns on `async`) no longer reaches the test build, and moq-net's self
  dev-dependency enables only `_relay` and `test-support` (`rs/moq-net/Cargo.toml:66`). A diff
  under `rs/moq-net/tests/` selects moq-net alone (`select.sh:57-59`), so about 115 test files
  that open with `#![cfg(feature = "async")]` (nearly all of `tests/integration/`, plus
  `tests/send.rs` and `tests/group_charge.rs`) compile to nothing and pass under
  `--no-tests=pass`. Add `async` to the self dev-dependency's features (or add
  `moq-net/async` in the test branch whenever moq-net is wanted, next to the moq-relay line); the
  no-async recipe still covers the feature-off build. Test: seed a file under
  `rs/moq-net/tests/integration/` and assert the test build gets `async`. Caused by
  [moq-dev/moq#9739](https://github.com/moq-dev/moq/pull/9739) (found by reviewer).
- **kio-macros is never selected.** `select.sh:43` keeps only manifests at `rs/<dir>/Cargo.toml`
  (to drop the `*-fuzz` crates), so the workspace member `rs/kio/macros` is dropped and a
  macro-only edit seeds just `kio`, skipping `kio-macros`' `tests/{machine,wrapper,ui}.rs`
  trybuild suite. Exclude fuzz crates by name or `/fuzz/` path instead of manifest depth, and map
  each changed path to the package whose manifest directory is its deepest prefix. Test: assert
  `rs/kio/macros/src/lib.rs` selects `kio-macros`. Caused by
  [moq-dev/moq#9770](https://github.com/moq-dev/moq/pull/9770) (found by reviewer).

Public API: none. Wire: none.
