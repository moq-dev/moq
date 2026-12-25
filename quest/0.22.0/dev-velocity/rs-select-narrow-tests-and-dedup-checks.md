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

Implementation:

1. **Narrow `test rs` off `--workspace` while preserving `mbx` cache keys
   (`sh/rs/select.sh:386-435`)**:
   - Derive the exact per-crate unified feature set from the full `--workspace
     --tests` feature resolution (including features enabled through other
     workspace members' normal and dev dependencies such as `moq-net/_kixel`,
     `moq-net/_relay`, `moq-net/_model`, `moq-net/_archive`, and
     `moq-tokio/_relay`, not just the explicit `--features` list in
     `select.sh`).
   - Pass `--package <selected...>` instead of `--workspace`, unifying that
     exact full-build feature set for every workspace crate in the selection's
     transitive dependency closure (via filtered `--features` or a checked
     dev-only workspace feature unifier crate whose feature map is verified
     against `--workspace --tests` in `sh/rs/select.test.py`).
   - Verify via `mbx` stats that a full build followed by a leaf-crate scoped
     build (e.g., `--package moq-boy`) gets 100% `mbx` dependency cache hits
     while only compiling and linking the selected crate's test binaries.
2. **Stop `check rs` from serially blocking `test rs` with redundant builds**:
   - `sh/rs/c-tests.sh:39` (`--syntax` mode called by `sh/rs/select.sh:364`):
     generate `moq.h` directly with `cbindgen` (matching `rs/libmoq/build.rs`)
     into a temp path or consume `OUT_DIR/include/moq.h` from an already-built
     `libmoq` instead of invoking a separate 18.4 s `cargo check --locked -p
     libmoq`.
   - `rs/xtask/src/jobs.rs:90-91` (`cargo doc --locked --no-deps`) and
     `sh/rs/select.sh:345` (`just rs lint-targets`): run `cargo doc` and
     `lint-targets` concurrently with `test rs` (using isolated check-only
     target dirs when `CHECK_PARALLEL_RUST=1`, or unified features where
     compatible) instead of holding `test rs` serially behind 55–65 s of
     `cargo doc` + `lint-targets`.
3. **Stabilize `rs_snippets` scratch path (`doc/lib/snippets/check.py:133`)**:
   - Replace `tempfile.TemporaryDirectory(dir=".tmp")` with a deterministic
     reused directory `.tmp/rs-snippets` (cleaning stale snippet `.rs` files
     while keeping `Cargo.toml` and `Cargo.lock` path-stable) so Cargo and
     `mbx` reuse compiled crates across runs.
4. **Verify**:
   - Measure leaf-crate and `moq-net`-scoped `just rs test`, `just rs lint`,
     and `rs_snippets` before and after via `quest gate` (checking both wall
     time and `mbx` hit rates).
   - Extend `sh/rs/select.test.py` for narrowed `--package` + dep-closure
     feature selection and run `just gh test` and `just ci`.

Public API: none. Wire: none.

## Related

- [/quest/0.22.0/dev-velocity/rs-cross-platform-and-ios.md](/quest/0.22.0/dev-velocity/rs-cross-platform-and-ios.md) - also edits `sh/rs/select.sh`
- [/quest/0.22.0/dev-velocity/shard-net-mux-tests.md](/quest/0.22.0/dev-velocity/shard-net-mux-tests.md) - reduces critical-path `lib (test)` compile inside `test rs`
