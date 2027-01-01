# [M] Move heavy strict checks async out of just ci to Nightly and release checks

## Goal

Rebalance `just ci` (and the `main` merge queue) so the highest-CPU-burn checks that do not need per-PR synchronous blocking run asynchronously post-merge (daily Nightly + pre-release verification via `weekly-release.yml` / `release` branch `just gate`, and later `quest.toml`'s `release-gate` tier once [release checks](/quest/0.24/release-checks.md) lands) instead of burning hundreds of CPU-hours/week across every local `just ci` (1,944 runs, 237.3h CPU in 7 days) and merge-queue run (651 runs, 38.8h wall on 64-core ARM64):

- **`rattle_miri`:** Measured at 4,217-14,487 CPU-s (1.2-4.0 CPU-h) and 8-18 min wall per Rattle queue run (`53093144563`, `53085415265`, `53161581837`), plus local Linux `just ci`. Hand-written Rust Miri (`just rs miri`) is already async (Weekly), while Rattle's generated Rust is already formally proved by `snek prove` on every PR.
- **`kani_*` formal proofs:** `kani_kuic` alone measured 735 CPU-s (196s wall) on `53161581837`; any edit to `rs/kio/src/` triggers all 7 Kani suites serially in `lane=kani`. Fast proofs (`verus_*` ~1s, `agda` <1s Nix cache hit) stay in `just ci`.
- **`rs_minimal`:** Measured at 56-274 CPU-s and 51-243s wall (32 serial `cargo check --no-default-features` invocations on a `kuic` PR, >90% spent in `--all-targets` on transitive dependents). Note that Nightly `Features (crates)` runs `--workspace --all-targets --no-default-features` (which unifies features across crates) and `Features (isolated)` checks only a fixed list that omits crates such as `moq-tokio` and `qmux`; therefore any per-PR cut of `rs_minimal` must be paired with running `rs_minimal --all` (or equivalent per-crate checks) in Nightly `features.yml` so no crate loses isolated `--no-default-features` coverage.
- **`dead_code` (`fallow`) and full-repo `biome` under `CI_STRICT`:** Measured at 35 CPU-s (`fallow`) + 34 CPU-s (full-repo `biome` even on 1-file TS edits) per JS PR (`53078734008`); dead exports never break runtime correctness and Nightly/Weekly Gate already checks the whole repo.
- **`AGENTS.md` local interop requirement:** `AGENTS.md` currently directs every wire, `moq-ffi`, or gateway PR to run `just test interop --all` (which builds frozen Go/Kotlin/Swift/GStreamer clients and contributed to 658 `just test` runs / 99.2h wall / 9m avg / 16.7m p90), even after `#15029` moved frozen bindings to Nightly.

Non-goals: moving the `check rattle` `--release` pass out of `just ci`; dropping any check without keeping async coverage; modifying `quest/0.24/release-checks.md` or `quest/0.24/nightly-batch.md` silently; moving fast blocking checks (`check rs`, `test rs`, `rs_cross`, `rs_send_depth`, `rs_doc`, `verus_*`, `agda`, `snek prove`, `js`, `js_test`, changed-file `biome`, active `py`/`c`/`cpp`) out of `just ci`.

## Plan

Decided 2027-01-01 (maintainer, `/quest-yolo` question prompt):

- **Rattle Miri:** ✅ move `rattle_miri` out of `just ci` to Weekly `suite-tests.yml`, signal-only, as [nightly batch](/quest/0.24/nightly-batch.md) and [release checks](/quest/0.24/release-checks.md) already classify Miri. Keep `just rattle-rust`'s debug and `--release` passes blocking in `just ci` (rejected: daily Miri with `--release` moved to Nightly and `just gate`; keeping both blocking).
- **Kani:** ✅ run `kani_<crate>` in `just ci` only on proof-file or Kani setup edits, and keep the full `suite-kani.yml` weekly. `verus_*` and `agda` stay blocking (rejected: daily full suite; keeping every diff-scoped `kani_*` blocking).
- **`rs_minimal`:** ✅ remove it from `just ci`, run the full `just rs minimal --all` in Nightly `features.yml`, and keep it in `just gate` (rejected: a `--lib` check of directly changed crates per PR; keeping it blocking).
- **`dead_code` and `biome`:** ✅ move `dead_code` to Nightly and `just gate`, and lint only changed files with `biome` under `CI_STRICT` unless `full=` inputs change (rejected: moving `dead_code` alone; keeping both whole-repo).
- **Interop guidance:** ✅ change `AGENTS.md` from `just test interop --all` to `just test interop --changed origin/main`, leaving the full client matrix to Nightly (rejected: building the frozen clients locally on every such PR).

**Important context on current release gating (before `quest/0.24/release-checks.md` lands):**
- `quest.toml` does not yet have a `release-gate` tier (that waits on `kixel-ai/quest`'s `release-check-target` in `/quest/0.24/release-checks.md`). Today, releases are gated by `release` branch's `queue-build.yml` (`just gate`), `nightly.yml`, and `weekly-release.yml` (which runs `just gate -proofs`).
- Both `/quest/0.24/release-checks.md` (2026-12-27) and `/quest/0.24/nightly-batch.md` (2026-12-24) plan `miri` and `kani` as weekly signal-only, but `rattle_miri` and `kani_*` block every `release` landing today through plain `just gate`, and `weekly-release.yml` also runs `rattle_miri`. The choices above move only what blocks `just ci` and the `main` queue. Both stay in `just gate`, since a backport has no Nightly behind it, until `release-checks.md` settles the release tier.

### Implementation

1. **`rattle_miri`:** Remove it from `sh/dispatch.d/rattle.sh`'s default `just ci` selection, keep it runnable via `CHECK_MODULES=rattle_miri`, and run every harness from Weekly `suite-tests.yml`. Keep it in `just gate` (`just ci --all`). Leave `sh/rattle-rust.sh`'s debug and `--release` passes as they are.
2. **`kani_*`:** In `sh/dispatch.d/proofs.sh`, trigger `kani_<crate>` in `just ci` only when a changed file under `rs/<crate>/` contains `kani::proof` or `cfg(kani)` (only `moq-auth` keeps its harness in `verify/`; the other 6 crates keep proofs under `rs/<crate>/src/`, e.g. `rs/kuic/src/*/proofs.rs`, `rs/kongest/src/pacer/proofs.rs`) or when `rs/<crate>/verify*/`, `rs/manual.just`, or `nix/kani.nix` changed. Keep every `kani_*` in `just gate`. Test in `sh/dispatch-query.test.py` that every registered Kani crate's proof files trigger its task, and that `--all` still selects `rattle_miri` and every `kani_*`.
3. **`rs_minimal`:** Remove it from `just ci`, add `just rs minimal --all` (`--lib` + `--all-targets` across every workspace library with features) to `features.yml`'s `isolated` shard, which runs without `workspace-hack`, and keep it in `just gate` so crates like `moq-tokio` and `qmux` never lose coverage.
4. **`dead_code` and strict `biome`:**
   - Keep `dead_code` (`fallow`) in `just gate` (`release` branch queue + `weekly-release.yml`), add it to daily `nightly.yml`, and remove it from per-PR diff-scoped `just ci`.
   - In `sh/dispatch.d/js.sh:check_biome`, stop forcing whole-repo `just biome` under `CI_STRICT` when `full=` did not match; rely on `full=` edits plus `just gate` / Nightly for whole-repo scans.
5. **`AGENTS.md` interop guidance:**
   - Update `AGENTS.md`'s Cross-Package Sync line from `just test interop --all` to `just test interop --changed origin/main` (paired with `test/interop/scope.py`'s active-binding selection), leaving the full 9-client matrix including frozen Go/Kotlin/Swift to Nightly `interop.yml`.
6. **Tests & docs:**
   - Update `sh/dispatch-query.test.py`, `sh/quest-tasks.test.py`, `sh/rs/select.test.py`, `CONTRIBUTING.md`, `quest.toml`, `/quest/0.24/nightly-batch.md`, and `/quest/0.24/release-checks.md` to match the approved policy, and run `just gh check`, `just gh test`, and `just ci`.

Public API: none. Wire: none.

## Related

- [Every release candidate runs moq's release checks on Quest's stable queue](/quest/0.24/release-checks.md) - future `stable` `release-gate` tier (currently classifies Miri/Kani as signal-only)
- [Nightly batches scoped to what changed](/quest/0.24/nightly-batch.md) - daily/weekly tier definitions (2026-12-24 trim)
- [moq-dev/moq#15027](https://github.com/moq-dev/moq/pull/15027) - added diff-scoped Verus, Kani, and Agda to `just ci`
- [moq-dev/moq#15028](https://github.com/moq-dev/moq/pull/15028) - added diff-scoped `rattle_miri` and `rs_minimal` to `just ci`
- [moq-dev/moq#15029](https://github.com/moq-dev/moq/pull/15029) - moved frozen Go/Kotlin/Swift binding checks to Nightly
