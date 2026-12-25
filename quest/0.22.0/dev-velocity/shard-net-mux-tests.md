# [M] Shard black-box tests out of moq-net and moq-mux lib (test)

## Goal

Black-box test modules in `moq-net` and `moq-mux` compile and link in 4–6
parallel coarse integration test harnesses instead of inside monolithic
`lib (test)` crates, cutting `test rs` critical-path compilation time while
introducing no new public API or private test hooks.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan`): ✅ shard existing black-box test
modules out of `#[cfg(test)]` in `moq-net` and `moq-mux` now in `0.22.0` using
only existing `pub`/`test-support` APIs (rejected: deferring until
`/quest/0.23/moq-wire-crate.md` and `/quest/0.24/prune-tests/README.md` shrink
them).

In `cargo --timings` from `main` queue run
([51708048897](https://github.com/moq-dev/moq/actions/runs/51708048897), 89.1 s
total build wall time):

- `moq-net lib (test)` takes **61.1 s** (`t=21.6..82.7 s`, **3.3x** slower than
  `moq-net lib`'s 18.7 s), compiling **181,165 LOC** of separate test files
  alongside ~188k prod LOC in a single `rustc` invocation.
- `moq-mux lib (test)` takes **42.3 s** (`t=46.8..89.1 s`, **3.1x** slower than
  `moq-mux lib`'s 13.6 s), the literal critical path of `test rs`, compiling
  **56,554 LOC** of test files in a single `rustc` invocation.
- From `t=65..89 s`, **60+ of 64 cores sit idle** waiting on these two single
  units (`t=75 s`: 2 active units; `t=85 s`: 1 active unit).

Implementation:

1. **Inventory movable black-box test files in `rs/moq-net/src/` and
   `rs/moq-mux/src/`**:
   - Identify test files under `rs/moq-net/src/` and `rs/moq-mux/src/` that
     only depend on public APIs and existing `test-support`/`_fuzz`/`_relay`
     dev-dependency features (zero `pub(crate)` or private struct-field access).
   - Keep white-box unit tests that reach private internals inside `lib (test)`;
     do **not** widen visibility (`pub`) or add new `_test` hooks solely to move
     a test.
2. **Group moved tests into 4–6 coarse integration harnesses per crate**:
   - Place moved `moq-net` test suites into coarse multi-module harnesses under
     `rs/moq-net/tests/` (or `rs/moq-net-tests/tests/`, grouped by subsystem
     such as session/cache/lite/ietf/model) and moved `moq-mux` suites into
     coarse harnesses under `rs/moq-mux/tests/` (e.g., cmaf/ts/catalog/export).
   - Keep the total number of new test binaries small (4–6 coarse harnesses,
     never 1 binary per file) so link cost stays low while `rustc` compiles the
     shards concurrently across idle cores and skips unchanged shards on edits.
3. **Preserve test selection, sanitizer runs, nextest filters, and metadata**:
   - Audit `sh/rs/tsan.sh` (`core` runs `-p kio -p kixel-net -p moq-net --lib`),
     `sh/rs/miri.sh` (`--lib` filtered to `model::frame::`), and
     `sh/rs/miri-seeds.sh` (names exact `moq-net` `--lib` tests): keep tests
     covered by `miri.sh` and `miri-seeds.sh` in `lib (test)` (or update their
     target paths), and extend `sh/rs/tsan.sh`'s `core` suite to include every
     new `moq-net` integration harness that exercises concurrent/threaded state
     so Nightly TSan/Miri never silently drop coverage.
   - Check `.config/nextest.toml`, `sh/rs/sweep.py`, and any explicit test
     target names in `rs/justfile`, `sh/rs/send-depth.sh`, and `quest.toml` so
     every moved test continues running under `just rs test` and `just rs sweep`.
   - Ensure `cargo publish --dry-run` / `rs/Cargo.nix` stays clean.
4. **Verify**:
   - Compare `cargo --timings` (`quest gate just rs test --no-run --timings`)
     before and after for `moq-net` and `moq-mux` `lib (test)` wall times and
     total `test rs` build wall time, and confirm total executed test count
     matches (`nextest list`).
   - Run `just ci`.

Public API: none. Wire: none.

## Related

- [/quest/0.23/moq-wire-crate.md](/quest/0.23/moq-wire-crate.md) - splits `moq-net` wire engines in `0.23`
- [/quest/0.22.0/dev-velocity/rs-select-narrow-tests-and-dedup-checks.md](/quest/0.22.0/dev-velocity/rs-select-narrow-tests-and-dedup-checks.md) - avoids linking untouched test binaries on scoped edits
