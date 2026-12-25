# [M] Narrow test rs builds off --workspace and deduplicate check rs passes

## Goal

Scoped `just rs test` builds and links only the selected crates' test binaries
while preserving full-build `mbx` cache keys via dep-closure workspace feature
unification, and `check rs` + `rs_snippets` stop blocking `test rs` behind
redundant feature-mismatched compilations and random temp paths.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan`): ✅ replace `--workspace` in
`sh/rs/select.sh:386` with `--package <selected...>` + dep-closure workspace
feature unification rather than keeping `--workspace` in CI or everywhere
(rejected: dropping `--workspace` locally only; keeping `--workspace`
everywhere).

In `cargo --timings` from `main` queue run
([51708048897](https://github.com/moq-dev/moq/actions/runs/51708048897)),
`test rs` took **89.1 s wall / 731.4 s CPU** (`5.6 GiB` written locally), with
**83.6% (611.5 s)** spent compiling and linking **95 test binaries** because
`sh/rs/select.sh:386` forces `--workspace` even on a leaf-crate diff. Ahead of
`test rs` in `lane=rust`, `check rs` (**49–125 s**) compiles core crates 3 more
times with mismatched features/wrappers: `cargo doc` (**28.6–35.8 s**),
`lint-targets` (**22.9–29.5 s**, 0–59 hits / 138–165 misses from 29 `_fuzz`
bench/example features), and `c-tests --syntax` (**18.4 s**, 11 misses just to
run `libmoq/build.rs` cbindgen). Separately, `doc/lib/snippets/check.py:133`
uses a random `TemporaryDirectory(dir=".tmp")`, busting Cargo fingerprints
every run (**20 s**, 20 misses).

Decided 2026-12-25 (maintainer, closing
[moq-dev/moq#13927](https://github.com/moq-dev/moq/pull/13927)): ✅ replan
around a workspace feature-unifier crate, one shared `libmoq` header generator,
and split Rust doc and lint lanes (rejected: that PR's partial version, which
rebuilt the feature union in `jq` inside `sh/rs/select.sh`, reused a `moq.h`
only when an earlier build had left one, and kept doc and lint ahead of tests).

Implementation:

1. **Feature-unifier crate**, so `test rs` drops `--workspace`
   (`sh/rs/select.sh:386-435`):
   - Add an unpublished crate beside `rs/workspace-hack`, which already unifies
     third-party features. It has one feature per workspace member, each turning
     on that member's workspace dependency closure with the exact features the
     full `--workspace --tests` build resolves. That includes features only
     other members enable, such as `moq-net/_relay` and `moq-net/_archive`.
   - A selection builds `--package <selected...>` plus the unifier with those
     members' features. It must not pull in crates outside the closure.
   - Generate the feature map from `cargo metadata`, and have
     `sh/rs/select.test.py` fail when it is stale.
2. **Shared `libmoq` header generator**:
   - Move the cbindgen config and `compat()` out of `rs/libmoq/build.rs` into
     one file that both `build.rs` and an `rs/xtask` command use.
   - `sh/rs/c-tests.sh --syntax` calls the command, so checking the C callers
     compiles no `libmoq` (18.4 s today). Test that both write the same bytes.
3. **Split doc and lint lanes** (`sh/dispatch.sh`):
   - Move `cargo doc` (`rs/xtask/src/jobs.rs:104`) and `lint-targets`
     (`sh/rs/select.sh:348`) out of the `rs` module into modules with
     `lane=rust`, a `parallel=` lane of their own, and a check-only
     `--target-dir` of their own, as `rs_cross` has: modules sharing `target/`
     would still wait on Cargo's lock. Under `CHECK_PARALLEL_RUST=1` neither
     then holds back `test rs`.
4. **Stable `rs_snippets` scratch path** (`doc/lib/snippets/check.py:133`): reuse
   `.tmp/rs-snippets` instead of a random directory, clearing stale snippets.
   The closed PR's version works (26 examples passed with `mbx` hits), so port it
   from `refs/pull/13927/head`.
5. **Verify**:
   - A full build followed by a leaf-crate build (such as `moq-boy`) gets every
     dependency from `mbx` and links only that crate's test binaries.
   - Measure leaf-crate and `moq-net` scoped `just rs test`, `just rs lint`, and
     `rs_snippets` before and after through `quest gate`: wall time and `mbx`
     hit rates.
   - Run `just gh test` and `just ci`.

Public API: none. Wire: none.

## Related

- [/quest/0.22.0/dev-velocity/shard-net-mux-tests.md](/quest/0.22.0/dev-velocity/shard-net-mux-tests.md) - reduces critical-path `lib (test)` compile inside `test rs`
