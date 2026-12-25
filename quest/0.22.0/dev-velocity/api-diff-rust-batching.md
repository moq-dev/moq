# [M] Speed up api-diff rustdoc lanes via topological waves and parallelism

## Goal

`just api-diff` cuts Rust API diff wall time while preserving exact per-crate
rustdoc JSON isolation (no blanket-impl drift from cross-crate feature
unification) by scheduling `sh/api-diff/isolated.py` in topological dependency
waves, scaling lane concurrency to host CPUs, and parallelizing crates.io index
fetches, `cargo semver-checks`, and `rust`/`js`/`ffi`/`floors` backends.

## Plan

In live `main` queue runs
([51708048897](https://github.com/moq-dev/moq/actions/runs/51708048897),
[51710685234](https://github.com/moq-dev/moq/actions/runs/51710685234),
[51709045442](https://github.com/moq-dev/moq/actions/runs/51709045442)),
`api-diff: rust` takes **72-79 s** even with 21 cached baselines; on `release`
queue run ([51702554323](https://github.com/moq-dev/moq/actions/runs/51702554323),
before `isolated.py` reached `release`), it took **468.6 s (7.8 min)** out of
869 s total.

Root causes verified in `main-queue` logs (`Merge queue _ CI/11_API diff.txt`)
and `sh/api-diff/isolated.py`:

- **Blanket-impl constraint (`sh/api-diff/isolated.py:8-12`)**: crates cannot
  simply be merged into one shared `cargo doc` command based on private-feature
  edges alone, because another crate's public features pull extra crates into a
  shared dependency, changing blanket impls in rustdoc JSON and causing false
  breaks against cached isolated baselines.
- **Unordered concurrent `mbx` misses + `LANES = 6` cap
  (`sh/api-diff/isolated.py:24`)**: `isolated.py` caps concurrency at 6 lanes
  even on 64-core runners, forcing 21 isolated crates into 4 sequential waves
  (**41 s** wall on `main`). Worse, jobs run in arbitrary order so 6 upper-layer
  crates (`moq-webrtc`, `moq-srt`, `moq-rtmp`, `moq-watch`, `moq-rtsp`,
  `moq-uring`) start concurrently before `moq-net` and `moq-mux` finish writing
  to `mbx`, causing all 6 lanes to miss `mbx` and compile `moq-net`/`moq-mux`
  simultaneously (5-8 misses / 16-19 s each; the same occurs on uncached
  crates.io baselines after a release, where `mbx` logs `not looked up` and
  recompiles `kixel-net`/`moq-net`/`moq-mux` cold in every lane).
- **Serial phases in `sh/api-diff/run.sh`**: `:214` curls
  `https://index.crates.io/...` serially across 28 crates (**4.5-12 s**),
  `:366-367` runs `cargo semver-checks` serially (~8 s), and `:560-563` runs
  `rust`, `js`, `ffi`, and `floors` backends serially.

Implementation:

1. **Schedule `sh/api-diff/isolated.py` in topological dependency waves and
   scale lane concurrency (`sh/api-diff/run.sh`, `sh/api-diff/isolated.py:22-30`)**:
   - Group isolated jobs (both current and uncached baselines) by workspace
     dependency depth (e.g., wave 1: `kio`/`kixel-net`/`kuic`/`qmux`; wave 2:
     `moq-net`; wave 3: `moq-json`/`hang`/`moq-mux`/`moq-tokio`; wave 4:
     `moq-hls`/`moq-rtmp`/`moq-srt`/`moq-rtsp`/`moq-webrtc`/`moq-watch`/
     `moq-archive`/`moq-auth`/`moq-stats`/`moq-uring`) so each layer populates
     `mbx` once before dependents start.
   - Raise the `LANES = 6` hard cap in `sh/api-diff/isolated.py:24` on
     high-core hosts (e.g., `cpus // CPUS_PER_LANE`, bounded by an env override
     or disk budget on small runners) so wide waves (like wave 4's 10+ leaf
     crates) finish in one wave instead of 3-4.
   - Keep per-crate isolation intact by default; only batch two crates into a
     single `cargo doc` invocation if their resolved dependency/feature graphs
     are provably identical and verified to emit byte-equivalent rustdoc JSON
     with zero blanket-impl drift (updating baseline cache keys accordingly if
     any batching is used).
2. **Reuse baseline manifest files without clobbering timestamps
   (`sh/api-diff/run.sh:60,324-334`)**:
   - Only rewrite `baseline-<crate>/Cargo.toml` and `Cargo.lock` when their
     contents actually differ (avoiding mtime bumps from `rm -rf "$out"` that
     invalidate Cargo's per-lane fingerprints across consecutive runs on
     persistent runners).
3. **Parallelize index fetches, `cargo semver-checks`, and backends
   (`sh/api-diff/run.sh:214,366-367,560-563`)**:
   - Fetch `index.crates.io` sparse-index entries concurrently (preserving retry
     behavior and deterministic crate ordering).
   - Run `cargo semver-checks` in parallel across CPU cores (preserving
     deterministic report row order).
   - Run independent backends (`rust`, `js`, `ffi`, `floors`) concurrently and
     assemble `report.md` in fixed backend order once all complete.
4. **Verify**:
   - Run `python3 sh/api-diff/run.test.py` and `just gh test`, confirming
     topological ordering, identical markdown reports against isolated runs,
     and clean failure handling.
   - Measure `quest gate just api-diff` before and after on both warm and cold
     baseline caches (checking `mbx` hit rates across waves).

Public API: none. Wire: none.

## Related

- [/quest/0.22.0/ci-local-api-diff.md](/quest/0.22.0/ci-local-api-diff.md) - runs scoped `api-diff` in `just ci` and in parallel with `Check` on `main`
- [/quest/0.22.0/api-diff-sibling-private-features.md](/quest/0.22.0/api-diff-sibling-private-features.md) - adds sibling-enabled private features to the checked surface
